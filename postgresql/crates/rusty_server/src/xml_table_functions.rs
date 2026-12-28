//! XML table, query, schema and database mapping functions.
//!
//! The `*_to_xml` family needs catalog and query access, so calls are
//! evaluated by the engine before planning and replaced with an equivalent
//! `xml(...)` constructor around the generated XML text.

use std::collections::BTreeSet;

use rusty_catalog::{Oid, RelKind, Relation};
use rusty_mvcc::{Snapshot, TransactionId};
use rusty_sql::ast::{
    Expr, ExprKind, FunctionArg, FunctionCall, Ident, Literal, ObjectName, Statement,
};
use rusty_types::datum::Datum;
use rusty_types::oid;

use crate::dispatch::QueryResult;
use crate::engine::EngineInner;
use crate::error::{DbError, sqlstate};

/// Namespace URI for `xsi` attributes.
const XSI_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema-instance";
/// Namespace URI for XML Schema elements.
const XSD_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema";

/// The kind of XML mapping requested by a `*_to_xml*` function name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    /// Data mapping (`*_to_xml`).
    Data,
    /// Schema mapping (`*_to_xmlschema`).
    Schema,
    /// Data plus schema mapping (`*_to_xml_and_xmlschema`).
    Both,
}

/// A table or view's identity and columns.
#[derive(Clone)]
struct TableInfo {
    /// Relation name.
    name: String,
    /// Namespace name.
    schema: String,
    /// Visible columns as `(name, type OID)`.
    columns: Vec<(String, u32)>,
}

/// Expansion state for one statement.
struct Context<'a> {
    /// The engine running the statement.
    engine: &'a mut EngineInner,
    /// Statement snapshot.
    snapshot: &'a Snapshot,
    /// Statement transaction ID.
    xid: TransactionId,
    /// Batch size for nested queries.
    batch_size: usize,
    /// Session ID for temporary namespaces.
    session_id: i32,
    /// Current database name.
    database: &'a str,
    /// Current effective role name.
    user: &'a str,
}

/// Replaces `*_to_xml*` calls whose arguments are constants with XML literals.
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_statement(
    engine: &mut EngineInner,
    statement: &mut Statement,
    snapshot: &Snapshot,
    xid: TransactionId,
    batch_size: usize,
    session_id: i32,
    database: &str,
    user: &str,
) -> Result<(), DbError> {
    let mut context = Context {
        engine,
        snapshot,
        xid,
        batch_size,
        session_id,
        database,
        user,
    };
    crate::user_functions::walk_statement_mut(statement, &mut |expr| {
        let ExprKind::Function(call) = &expr.kind else {
            return Ok(());
        };
        let name = call
            .name
            .parts
            .last()
            .map(|part| part.value.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_xml_table_function(&name) {
            return Ok(());
        }
        if let Some(xml) = context.evaluate(&name, call)? {
            expr.kind = xml_constructor_expr(&xml, expr.span);
        }
        Ok(())
    })
}

/// Returns whether `statement` calls one of the XML table mapping functions.
pub(crate) fn statement_uses_function(statement: &Statement) -> bool {
    let mut probe = statement.clone();
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind {
            let name = call
                .name
                .parts
                .last()
                .map(|part| part.value.to_ascii_lowercase())
                .unwrap_or_default();
            if is_xml_table_function(&name) {
                found = true;
            }
        }
        Ok(())
    });
    found
}

/// Returns whether `name` is one of the XML table mapping functions.
fn is_xml_table_function(name: &str) -> bool {
    matches!(
        name,
        "table_to_xml"
            | "table_to_xmlschema"
            | "table_to_xml_and_xmlschema"
            | "query_to_xml"
            | "query_to_xmlschema"
            | "query_to_xml_and_xmlschema"
            | "schema_to_xml"
            | "schema_to_xmlschema"
            | "schema_to_xml_and_xmlschema"
            | "database_to_xml"
            | "database_to_xmlschema"
            | "database_to_xml_and_xmlschema"
            | "cursor_to_xml"
            | "cursor_to_xmlschema"
    )
}

impl Context<'_> {
    /// Evaluates one call, returning `None` when an argument is not constant.
    fn evaluate(&mut self, name: &str, call: &FunctionCall) -> Result<Option<String>, DbError> {
        let (base, variant) = if let Some(base) = name.strip_suffix("_to_xml_and_xmlschema") {
            (base, Variant::Both)
        } else if let Some(base) = name.strip_suffix("_to_xmlschema") {
            (base, Variant::Schema)
        } else if let Some(base) = name.strip_suffix("_to_xml") {
            (base, Variant::Data)
        } else {
            return Ok(None);
        };

        if base == "cursor" {
            return Err(DbError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                format!("{name} is not supported"),
            ));
        }

        let args: Vec<&Expr> = call
            .args
            .iter()
            .map(|arg| {
                let FunctionArg::Expr(expr) = arg;
                expr
            })
            .collect();
        let expected = if base == "database" { 3 } else { 4 };
        if args.len() != expected {
            return Ok(None);
        }

        let (source_text, nulls_index, forest_index, namespace_index) = if base == "database" {
            (None, 0, 1, 2)
        } else {
            let Some(source) = constant_string(args[0]) else {
                return Ok(None);
            };
            (Some(source), 1, 2, 3)
        };
        let Some(nulls) = constant_bool(args[nulls_index]) else {
            return Ok(None);
        };
        let Some(tableforest) = constant_bool(args[forest_index]) else {
            return Ok(None);
        };
        let Some(targetns) = constant_string(args[namespace_index]) else {
            return Ok(None);
        };

        match base {
            "table" => {
                let table = resolve_table(self.engine, &source_text.unwrap_or_default())?;
                match variant {
                    Variant::Schema => Ok(Some(self.render_table_schema(
                        &table,
                        nulls,
                        tableforest,
                        &targetns,
                    ))),
                    Variant::Data => Ok(Some(self.render_table_data(
                        &table,
                        nulls,
                        tableforest,
                        &targetns,
                        None,
                    )?)),
                    Variant::Both => {
                        let schema = self.render_table_schema(
                            &table,
                            nulls,
                            tableforest,
                            &targetns,
                        );
                        Ok(Some(self.render_table_data(
                            &table,
                            nulls,
                            tableforest,
                            &targetns,
                            Some(&schema),
                        )?))
                    }
                }
            }
            "query" => {
                let query = source_text.unwrap_or_default();
                let result = self.execute_query(&query)?;
                let columns = query_columns(&result);
                match variant {
                    Variant::Schema => Ok(Some(render_table_xmlschema(
                        None,
                        None,
                        &columns,
                        self.database,
                        nulls,
                        tableforest,
                        &targetns,
                    ))),
                    Variant::Data => Ok(Some(render_data_xml(
                        &result,
                        None,
                        nulls,
                        tableforest,
                        &targetns,
                        true,
                        None,
                    ))),
                    Variant::Both => {
                        let schema = render_table_xmlschema(
                            None,
                            None,
                            &columns,
                            self.database,
                            nulls,
                            tableforest,
                            &targetns,
                        );
                        Ok(Some(render_data_xml(
                            &result,
                            None,
                            nulls,
                            tableforest,
                            &targetns,
                            true,
                            Some(&schema),
                        )))
                    }
                }
            }
            "schema" => {
                let schema_name = source_text.unwrap_or_default();
                let namespace = self
                    .engine
                    .catalog
                    .namespaces()
                    .find(|namespace| namespace.name == schema_name)
                    .map(|namespace| (namespace.oid, namespace.name.clone()))
                    .or_else(|| {
                        self.engine
                            .catalog
                            .namespace(&schema_name)
                            .ok()
                            .map(|namespace| (namespace.oid, namespace.name.clone()))
                    })
                    .ok_or_else(|| {
                        DbError::new(
                            sqlstate::INVALID_SCHEMA_NAME,
                            format!("schema \"{schema_name}\" does not exist"),
                        )
                    })?;
                let table_names = schema_table_names(self.engine, namespace.0);
                match variant {
                    Variant::Schema => Ok(Some(self.render_schema_schema(
                        &namespace.1,
                        &table_names,
                        nulls,
                        tableforest,
                        &targetns,
                    ))),
                    Variant::Data => Ok(Some(self.render_schema_data(
                        &namespace.1,
                        &table_names,
                        nulls,
                        tableforest,
                        &targetns,
                        true,
                        None,
                    )?)),
                    Variant::Both => {
                        let schema = self.render_schema_schema(
                            &namespace.1,
                            &table_names,
                            nulls,
                            tableforest,
                            &targetns,
                        );
                        Ok(Some(self.render_schema_data(
                            &namespace.1,
                            &table_names,
                            nulls,
                            tableforest,
                            &targetns,
                            true,
                            Some(&schema),
                        )?))
                    }
                }
            }
            "database" => {
                let schemas = database_schemas(self.engine);
                match variant {
                    Variant::Schema => Ok(Some(self.render_database_schema(
                        &schemas,
                        nulls,
                        tableforest,
                        &targetns,
                    ))),
                    Variant::Data => Ok(Some(self.render_database_data(
                        &schemas,
                        nulls,
                        tableforest,
                        &targetns,
                        true,
                        None,
                    )?)),
                    Variant::Both => {
                        let schema = self.render_database_schema(
                            &schemas,
                            nulls,
                            tableforest,
                            &targetns,
                        );
                        Ok(Some(self.render_database_data(
                            &schemas,
                            nulls,
                            tableforest,
                            &targetns,
                            true,
                            Some(&schema),
                        )?))
                    }
                }
            }
            _ => Ok(None),
        }
    }

    /// Executes a nested SELECT.
    fn execute_query(&mut self, query: &str) -> Result<QueryResult, DbError> {
        let statements = rusty_sql::parse_sql(query).map_err(|error| {
            DbError::new(
                sqlstate::SYNTAX_ERROR,
                format!("{} at or near \"{}\"", error.message, error.near),
            )
        })?;
        let statement = statements
            .into_iter()
            .find(|statement| !matches!(statement, Statement::Empty(_)))
            .ok_or_else(|| DbError::new("22000", "invalid query"))?;
        if !matches!(statement, Statement::Select(_)) {
            return Err(DbError::new("22000", "invalid query"));
        }
        self.engine.select(
            &statement,
            &[],
            self.snapshot,
            self.xid,
            self.batch_size,
            self.session_id,
            self.user,
        )
    }

    /// Executes `SELECT *` for a relation.
    fn table_query(&mut self, table: &TableInfo) -> Result<QueryResult, DbError> {
        let query = format!(
            "SELECT * FROM {}.{}",
            quote_identifier(&table.schema),
            quote_identifier(&table.name)
        );
        self.execute_query(&query)
    }

    /// Renders the data XML for a table.
    fn render_table_data(
        &mut self,
        table: &TableInfo,
        nulls: bool,
        tableforest: bool,
        targetns: &str,
        xmlschema: Option<&str>,
    ) -> Result<String, DbError> {
        let result = self.table_query(table)?;
        Ok(render_data_xml(
            &result,
            Some(&table.name),
            nulls,
            tableforest,
            targetns,
            true,
            xmlschema,
        ))
    }

    /// Renders the XML schema for a table.
    fn render_table_schema(
        &self,
        table: &TableInfo,
        nulls: bool,
        tableforest: bool,
        targetns: &str,
    ) -> String {
        render_table_xmlschema(
            Some(&table.name),
            Some(&table.schema),
            &table.columns,
            self.database,
            nulls,
            tableforest,
            targetns,
        )
    }

    /// Renders data XML for one schema.
    fn render_schema_data(
        &mut self,
        schema_name: &str,
        table_names: &[String],
        nulls: bool,
        tableforest: bool,
        targetns: &str,
        top_level: bool,
        xmlschema: Option<&str>,
    ) -> Result<String, DbError> {
        let mapped_schema = map_identifier(schema_name);
        let mut out = String::new();
        append_root_start(
            &mut out,
            &mapped_schema,
            targetns,
            top_level,
            xmlschema.is_some(),
        );
        out.push('\n');
        if let Some(schema) = xmlschema {
            out.push_str(schema);
            out.push_str("\n\n");
        }
        for table_name in table_names {
            let table = TableInfo {
                name: table_name.clone(),
                schema: schema_name.to_owned(),
                columns: Vec::new(),
            };
            let result = self.table_query(&table)?;
            let data = render_data_xml(
                &result,
                Some(table_name),
                nulls,
                tableforest,
                targetns,
                false,
                None,
            );
            out.push_str(&data);
            out.push('\n');
        }
        out.push_str("</");
        out.push_str(&mapped_schema);
        out.push_str(">\n");
        Ok(out)
    }

    /// Renders the XML schema for one schema.
    fn render_schema_schema(
        &self,
        schema_name: &str,
        table_names: &[String],
        nulls: bool,
        tableforest: bool,
        targetns: &str,
    ) -> String {
        let tables: Vec<TableInfo> = table_names
            .iter()
            .filter_map(|name| {
                resolve_table_in_schema(self.engine, schema_name, name).ok()
            })
            .collect();
        render_schema_xmlschema(
            schema_name,
            &tables,
            self.database,
            nulls,
            tableforest,
            targetns,
        )
    }

    /// Renders data XML for the whole database.
    fn render_database_data(
        &mut self,
        schemas: &[(Oid, String)],
        nulls: bool,
        tableforest: bool,
        targetns: &str,
        top_level: bool,
        xmlschema: Option<&str>,
    ) -> Result<String, DbError> {
        let mapped_database = map_identifier(self.database);
        let mut out = String::new();
        append_root_start(
            &mut out,
            &mapped_database,
            targetns,
            top_level,
            xmlschema.is_some(),
        );
        out.push('\n');
        if let Some(schema) = xmlschema {
            out.push_str(schema);
            out.push_str("\n\n");
        }
        for (schema_oid, schema_name) in schemas {
            let table_names = schema_table_names(self.engine, *schema_oid);
            let data = self.render_schema_data(
                schema_name,
                &table_names,
                nulls,
                tableforest,
                targetns,
                false,
                None,
            )?;
            out.push_str(&data);
            out.push('\n');
        }
        out.push_str("</");
        out.push_str(&mapped_database);
        out.push_str(">\n");
        Ok(out)
    }

    /// Renders the XML schema for the whole database.
    fn render_database_schema(
        &self,
        schemas: &[(Oid, String)],
        nulls: bool,
        tableforest: bool,
        targetns: &str,
    ) -> String {
        let mut schema_groups: Vec<(String, Vec<TableInfo>)> = Vec::new();
        for (oid, name) in schemas {
            let names = schema_table_names(self.engine, *oid);
            let tables = names
                .iter()
                .filter_map(|table| resolve_table_in_schema(self.engine, name, table).ok())
                .collect();
            schema_groups.push((name.clone(), tables));
        }
        render_database_xmlschema(
            self.database,
            &schema_groups,
            nulls,
            tableforest,
            targetns,
        )
    }
}

/// Resolves an argument naming a relation (regclass input).
fn resolve_table(engine: &EngineInner, text: &str) -> Result<TableInfo, DbError> {
    let trimmed = text.trim();
    let relation: Relation = if let Ok(raw) = trimmed.parse::<u32>() {
        match engine.catalog.relation_by_oid(Oid::new(raw)) {
            Ok(relation) => relation.clone(),
            Err(_) => resolve_table_by_name(engine, trimmed)?,
        }
    } else {
        resolve_table_by_name(engine, trimmed)?
    };
    let schema = engine
        .catalog
        .namespace_by_oid(relation.namespace)
        .map(|namespace| namespace.name.clone())
        .unwrap_or_else(|_| "public".to_owned());
    let columns = relation
        .visible_attributes()
        .map(|attribute| (attribute.name.clone(), attribute.type_oid.value()))
        .collect();
    Ok(TableInfo {
        name: relation.name,
        schema,
        columns,
    })
}

/// Resolves a relation by SQL name.
fn resolve_table_by_name(engine: &EngineInner, text: &str) -> Result<Relation, DbError> {
    let name = parse_object_name(text);
    engine
        .resolve_relation(&name)
        .map(Clone::clone)
        .map_err(|_| {
            let display = name
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_else(|| text.to_owned());
            DbError::new("42P01", format!("relation \"{display}\" does not exist"))
        })
}

/// Resolves a relation by namespace and name.
fn resolve_table_in_schema(
    engine: &EngineInner,
    schema_name: &str,
    table_name: &str,
) -> Result<TableInfo, DbError> {
    let relation = engine
        .catalog
        .relations_in(
            engine
                .catalog
                .namespaces()
                .find(|namespace| namespace.name == schema_name)
                .map(|namespace| namespace.oid)
                .ok_or_else(|| {
                    DbError::new(
                        sqlstate::INVALID_SCHEMA_NAME,
                        format!("schema \"{schema_name}\" does not exist"),
                    )
                })?,
        )
        .find(|relation| relation.name == table_name)
        .cloned()
        .ok_or_else(|| {
            DbError::new(
                "42P01",
                format!("relation \"{table_name}\" does not exist"),
            )
        })?;
    let columns = relation
        .visible_attributes()
        .map(|attribute| (attribute.name.clone(), attribute.type_oid.value()))
        .collect();
    Ok(TableInfo {
        name: relation.name,
        schema: schema_name.to_owned(),
        columns,
    })
}

/// Parses a possibly schema-qualified SQL name.
fn parse_object_name(text: &str) -> ObjectName {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut chars = text.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            quoted = true;
            was_quoted = true;
        } else if ch == '.' {
            let value = if was_quoted {
                std::mem::take(&mut current)
            } else {
                std::mem::take(&mut current).trim().to_ascii_lowercase()
            };
            parts.push(Ident {
                value,
                quoted: was_quoted,
                span: rusty_sql::Span::default(),
            });
            was_quoted = false;
        } else {
            current.push(ch);
        }
    }
    let value = if was_quoted {
        current
    } else {
        current.trim().to_ascii_lowercase()
    };
    parts.push(Ident {
        value,
        quoted: was_quoted,
        span: rusty_sql::Span::default(),
    });
    ObjectName {
        parts,
        span: rusty_sql::Span::default(),
    }
}

/// Returns the mapped table names in a namespace.
fn schema_table_names(engine: &EngineInner, namespace: Oid) -> Vec<String> {
    let mut names: Vec<String> = engine
        .catalog
        .relations_in(namespace)
        .filter(|relation| {
            matches!(
                relation.relkind,
                RelKind::Table | RelKind::MaterializedView | RelKind::View
            )
        })
        .map(|relation| relation.name.clone())
        .collect();
    names.sort();
    names
}

/// Returns the user-visible schemas in XML mapping order.
fn database_schemas(engine: &EngineInner) -> Vec<(Oid, String)> {
    let mut schemas: Vec<(Oid, String)> = engine
        .catalog
        .namespaces()
        .filter(|namespace| {
            !namespace.name.starts_with("pg_") && namespace.name != "information_schema"
        })
        .map(|namespace| (namespace.oid, namespace.name.clone()))
        .collect();
    schemas.sort_by(|left, right| left.1.cmp(&right.1));
    schemas
}

/// Quotes an SQL identifier.
fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Extracts a constant string from an AST expression.
fn constant_string(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Literal(Literal::String(value))
        | ExprKind::Literal(Literal::Number(value)) => Some(value.clone()),
        ExprKind::Literal(Literal::Boolean(value)) => Some(if *value {
            "true".to_owned()
        } else {
            "false".to_owned()
        }),
        ExprKind::Literal(Literal::Null) => None,
        ExprKind::TypedLiteral(typed) => Some(typed.value.clone()),
        ExprKind::Cast { expr, .. } | ExprKind::Nested(expr) => constant_string(expr),
        ExprKind::Unary { op, expr } => {
            let value = constant_string(expr)?;
            match op {
                rusty_sql::ast::UnaryOp::Plus => Some(value),
                rusty_sql::ast::UnaryOp::Minus => Some(format!("-{value}")),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extracts a constant boolean from an AST expression.
fn constant_bool(expr: &Expr) -> Option<bool> {
    match &expr.kind {
        ExprKind::Literal(Literal::Boolean(value)) => Some(*value),
        ExprKind::Literal(Literal::String(value)) => match value.to_ascii_lowercase().as_str() {
            "true" | "t" | "1" | "yes" | "on" => Some(true),
            "false" | "f" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        ExprKind::Literal(Literal::Number(value)) => match value.as_str() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        },
        ExprKind::Cast { expr, .. } | ExprKind::Nested(expr) => constant_bool(expr),
        _ => None,
    }
}

/// Builds the AST expression `xml('<xml>')`.
fn xml_constructor_expr(xml: &str, span: rusty_sql::Span) -> ExprKind {
    let call = FunctionCall {
        name: ObjectName {
            parts: vec![Ident {
                value: "xml".to_owned(),
                quoted: false,
                span,
            }],
            span,
        },
        args: vec![FunctionArg::Expr(Expr {
            kind: ExprKind::Literal(Literal::String(xml.to_owned())),
            span,
        })],
        distinct: false,
        star: false,
        variadic: false,
        order_by: Vec::new(),
        within_group: Vec::new(),
        filter: None,
        over: None,
        span,
    };
    ExprKind::Function(call)
}

/// Extracts field names and type OIDs from a query result.
fn query_columns(result: &QueryResult) -> Vec<(String, u32)> {
    result
        .fields
        .iter()
        .map(|field| {
            (
                field.name.clone(),
                u32::try_from(field.type_oid).unwrap_or(0),
            )
        })
        .collect()
}

/// Appends an XML data root start tag.
fn append_root_start(
    out: &mut String,
    element: &str,
    targetns: &str,
    top_level: bool,
    with_schema: bool,
) {
    out.push('<');
    out.push_str(element);
    if top_level {
        out.push_str(" xmlns:xsi=\"");
        out.push_str(XSI_NAMESPACE);
        out.push('"');
        if !targetns.is_empty() {
            out.push_str(" xmlns=\"");
            out.push_str(&escape_attribute(targetns));
            out.push('"');
        }
    }
    if with_schema {
        if targetns.is_empty() {
            out.push_str(" xsi:noNamespaceSchemaLocation=\"#\"");
        } else {
            out.push_str(" xsi:schemaLocation=\"");
            out.push_str(&escape_attribute(targetns));
            out.push_str(" #\"");
        }
    }
    out.push_str(">\n");
}

/// Appends a row's column elements.
fn append_columns(
    out: &mut String,
    fields: &[rusty_pgwire::FieldDescription],
    row: &[Datum],
    nulls: bool,
) {
    for (index, field) in fields.iter().enumerate() {
        let column = map_identifier(&field.name);
        match row.get(index) {
            None | Some(Datum::Null) => {
                if nulls {
                    out.push_str("  <");
                    out.push_str(&column);
                    out.push_str(" xsi:nil=\"true\"/>\n");
                }
            }
            Some(value) => {
                out.push_str("  <");
                out.push_str(&column);
                out.push('>');
                out.push_str(&escape_text(&value.to_string()));
                out.push_str("</");
                out.push_str(&column);
                out.push_str(">\n");
            }
        }
    }
}

/// Renders data XML from a query result.
fn render_data_xml(
    result: &QueryResult,
    table_name: Option<&str>,
    nulls: bool,
    tableforest: bool,
    targetns: &str,
    top_level: bool,
    xmlschema: Option<&str>,
) -> String {
    let mapped_table = table_name.map(map_identifier);
    let mut out = String::new();
    if tableforest {
        if let Some(schema) = xmlschema {
            out.push_str(schema);
            out.push_str("\n\n");
        }
        let element = mapped_table.as_deref().unwrap_or("row");
        for row in &result.rows {
            append_root_start(&mut out, element, targetns, top_level, false);
            append_columns(&mut out, &result.fields, row, nulls);
            out.push_str("</");
            out.push_str(element);
            out.push_str(">\n\n");
        }
    } else {
        let root = mapped_table.as_deref().unwrap_or("table");
        append_root_start(&mut out, root, targetns, top_level, xmlschema.is_some());
        out.push('\n');
        if let Some(schema) = xmlschema {
            out.push_str(schema);
            out.push_str("\n\n");
        }
        for row in &result.rows {
            out.push_str("<row>\n");
            append_columns(&mut out, &result.fields, row, nulls);
            out.push_str("</row>\n\n");
        }
        out.push_str("</");
        out.push_str(root);
        out.push_str(">\n");
    }
    out
}

/// Escapes XML text content.
fn escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
    out
}

/// Escapes an XML attribute value.
fn escape_attribute(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
    out
}

/// Maps an SQL identifier to an XML name.
fn map_identifier(ident: &str) -> String {
    if ident.is_empty() {
        return "_x005F_".to_owned();
    }
    let leading_xml = ident
        .get(0..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("xml"));
    let mut out = String::with_capacity(ident.len());
    let mut chars = ident.chars().peekable();
    let mut first = true;
    while let Some(ch) = chars.next() {
        if ch == ':' {
            out.push_str("_x003A_");
        } else if ch == '_' && chars.peek() == Some(&'x') {
            out.push_str("_x005F_");
        } else if first && leading_xml {
            if ch == 'x' {
                out.push_str("_x0078_");
            } else {
                out.push_str("_x0058_");
            }
        } else if (first && !is_xml_name_start(ch)) || (!first && !is_xml_name_char(ch)) {
            out.push_str(&format!("_x{:04X}_", ch as u32));
        } else {
            out.push(ch);
        }
        first = false;
    }
    out
}

/// Returns whether `ch` can start an XML name.
fn is_xml_name_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic() || (!ch.is_ascii() && ch as u32 >= 0xC0)
}

/// Returns whether `ch` can continue an XML name.
fn is_xml_name_char(ch: char) -> bool {
    is_xml_name_start(ch) || ch.is_ascii_digit() || ch == '-' || ch == '.'
}

/// Returns the SQL/XML type name for a type OID.
fn xml_type_name(type_oid: u32) -> String {
    match type_oid {
        oid::OID_BPCHAR => "CHAR".to_owned(),
        oid::OID_VARCHAR => "VARCHAR".to_owned(),
        oid::OID_TEXT | oid::OID_NAME => "TEXT".to_owned(),
        oid::OID_NUMERIC => "NUMERIC".to_owned(),
        oid::OID_INT2 => "SMALLINT".to_owned(),
        oid::OID_INT4 => "INTEGER".to_owned(),
        oid::OID_INT8 => "BIGINT".to_owned(),
        oid::OID_FLOAT4 => "REAL".to_owned(),
        oid::OID_FLOAT8 => "DOUBLE".to_owned(),
        oid::OID_BOOL => "BOOLEAN".to_owned(),
        oid::OID_TIME => "TIME".to_owned(),
        oid::OID_TIMETZ => "TIME_WTZ".to_owned(),
        oid::OID_TIMESTAMP => "TIMESTAMP".to_owned(),
        oid::OID_TIMESTAMPTZ => "TIMESTAMP_WTZ".to_owned(),
        oid::OID_DATE => "DATE".to_owned(),
        oid::OID_XML => "XML".to_owned(),
        oid::OID_BYTEA => "BYTEA".to_owned(),
        other => format!("TYPE_{other}"),
    }
}

/// Returns an XML Schema simpleType/complexType for a type OID.
fn simple_type_xml(type_oid: u32) -> String {
    if type_oid == oid::OID_XML {
        return "<xsd:complexType mixed=\"true\">\n  <xsd:sequence>\n    <xsd:any name=\"element\" minOccurs=\"0\" maxOccurs=\"unbounded\" processContents=\"skip\"/>\n  </xsd:sequence>\n</xsd:complexType>\n".to_owned();
    }
    let name = xml_type_name(type_oid);
    let base = match type_oid {
        oid::OID_INT2 => "xsd:short",
        oid::OID_INT4 => "xsd:int",
        oid::OID_INT8 => "xsd:long",
        oid::OID_FLOAT4 => "xsd:float",
        oid::OID_FLOAT8 => "xsd:double",
        oid::OID_BOOL => "xsd:boolean",
        oid::OID_DATE => "xsd:date",
        oid::OID_TIME | oid::OID_TIMETZ => "xsd:time",
        oid::OID_TIMESTAMP | oid::OID_TIMESTAMPTZ => "xsd:dateTime",
        oid::OID_BYTEA => "xsd:hexBinary",
        oid::OID_NUMERIC => "xsd:decimal",
        _ => "xsd:string",
    };
    format!(
        "<xsd:simpleType name=\"{name}\">\n  <xsd:restriction base=\"{base}\"/>\n</xsd:simpleType>\n"
    )
}

/// Returns the start of an XML Schema document.
fn xsd_schema_start(targetns: &str) -> String {
    let mut out = format!("<xsd:schema\n    xmlns:xsd=\"{XSD_NAMESPACE}\"");
    if !targetns.is_empty() {
        out.push_str("\n    targetNamespace=\"");
        out.push_str(&escape_attribute(targetns));
        out.push_str("\"\n    elementFormDefault=\"qualified\"");
    }
    out.push_str(">\n\n");
    out
}

/// Returns a type name for a table, or generic names for a query.
fn table_type_names(
    table_name: Option<&str>,
    schema: Option<&str>,
    database: &str,
) -> (String, String) {
    match table_name {
        Some(name) => (
            format!(
                "RowType.{}.{}.{}",
                map_identifier(database),
                map_identifier(schema.unwrap_or("public")),
                map_identifier(name)
            ),
            format!(
                "TableType.{}.{}.{}",
                map_identifier(database),
                map_identifier(schema.unwrap_or("public")),
                map_identifier(name)
            ),
        ),
        None => ("RowType".to_owned(), "TableType".to_owned()),
    }
}

/// Returns an `xsd:complexType` for a row.
fn render_row_complex_type(
    type_name: &str,
    columns: &[(String, u32)],
    nulls: bool,
) -> String {
    let mut out = format!(
        "<xsd:complexType name=\"{}\">\n  <xsd:sequence>\n",
        escape_attribute(type_name)
    );
    for (column, type_oid) in columns {
        let type_name = xml_type_name(*type_oid);
        let occurrence = if nulls {
            " nillable=\"true\""
        } else {
            " minOccurs=\"0\""
        };
        out.push_str(&format!(
            "    <xsd:element name=\"{}\" type=\"{}\"{}></xsd:element>\n",
            escape_attribute(&map_identifier(column)),
            escape_attribute(&type_name),
            occurrence
        ));
    }
    out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
    out
}

/// Returns an `xsd:complexType` for a table.
fn render_table_complex_type(type_name: &str, row_type: &str) -> String {
    format!(
        "<xsd:complexType name=\"{}\">\n  <xsd:sequence>\n    <xsd:element name=\"row\" type=\"{}\" minOccurs=\"0\" maxOccurs=\"unbounded\"/>\n  </xsd:sequence>\n</xsd:complexType>\n\n",
        escape_attribute(type_name),
        escape_attribute(row_type)
    )
}

/// Collects simpleType definitions for columns.
fn collect_simple_types<'a>(
    columns: impl Iterator<Item = &'a [(String, u32)]>,
) -> String {
    let mut types = BTreeSet::new();
    for column_set in columns {
        for (_, type_oid) in column_set {
            types.insert(*type_oid);
        }
    }
    let mut out = String::new();
    for type_oid in types {
        out.push_str(&simple_type_xml(type_oid));
    }
    out
}

/// Renders the XML Schema for one table or query result.
fn render_table_xmlschema(
    table_name: Option<&str>,
    schema: Option<&str>,
    columns: &[(String, u32)],
    database: &str,
    nulls: bool,
    tableforest: bool,
    targetns: &str,
) -> String {
    let mut out = xsd_schema_start(targetns);
    out.push_str(&collect_simple_types(std::iter::once(columns)));
    let (row_type, table_type) = table_type_names(table_name, schema, database);
    out.push_str(&render_row_complex_type(&row_type, columns, nulls));
    let element_name = match table_name {
        Some(name) => map_identifier(name),
        None => {
            if tableforest {
                "row".to_owned()
            } else {
                "table".to_owned()
            }
        }
    };
    if tableforest {
        out.push_str(&format!(
            "<xsd:element name=\"{}\" type=\"{}\"/>\n\n",
            escape_attribute(&element_name),
            escape_attribute(&row_type)
        ));
    } else {
        out.push_str(&render_table_complex_type(&table_type, &row_type));
        out.push_str(&format!(
            "<xsd:element name=\"{}\" type=\"{}\"/>\n\n",
            escape_attribute(&element_name),
            escape_attribute(&table_type)
        ));
    }
    out.push_str("</xsd:schema>");
    out
}

/// Renders the XML Schema for one schema.
fn render_schema_xmlschema(
    schema_name: &str,
    tables: &[TableInfo],
    database: &str,
    nulls: bool,
    tableforest: bool,
    targetns: &str,
) -> String {
    let mut out = xsd_schema_start(targetns);
    out.push_str(&collect_simple_types(
        tables.iter().map(|table| table.columns.as_slice()),
    ));
    let mut schema_element_names = Vec::new();
    for table in tables {
        let (row_type, table_type) =
            table_type_names(Some(&table.name), Some(schema_name), database);
        out.push_str(&render_row_complex_type(&row_type, &table.columns, nulls));
        if !tableforest {
            out.push_str(&render_table_complex_type(&table_type, &row_type));
        }
        schema_element_names.push((
            map_identifier(&table.name),
            if tableforest { row_type } else { table_type },
        ));
    }
    let schema_type = format!(
        "SchemaType.{}.{}",
        map_identifier(database),
        map_identifier(schema_name)
    );
    out.push_str(&format!(
        "<xsd:complexType name=\"{}\">\n  <xsd:sequence>\n",
        escape_attribute(&schema_type)
    ));
    for (name, type_name) in &schema_element_names {
        let occurrence = if tableforest {
            " minOccurs=\"0\" maxOccurs=\"unbounded\""
        } else {
            ""
        };
        out.push_str(&format!(
            "    <xsd:element name=\"{}\" type=\"{}\"{}/>\n",
            escape_attribute(name),
            escape_attribute(type_name),
            occurrence
        ));
    }
    out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
    out.push_str(&format!(
        "<xsd:element name=\"{}\" type=\"{}\"/>\n\n",
        escape_attribute(&map_identifier(schema_name)),
        escape_attribute(&schema_type)
    ));
    out.push_str("</xsd:schema>");
    out
}

/// Renders the XML Schema for the whole database.
fn render_database_xmlschema(
    database: &str,
    schemas: &[(String, Vec<TableInfo>)],
    nulls: bool,
    tableforest: bool,
    targetns: &str,
) -> String {
    let mut out = xsd_schema_start(targetns);
    out.push_str(&collect_simple_types(schemas.iter().flat_map(|(_, tables)| {
        tables.iter().map(|table| table.columns.as_slice())
    })));
    let mut schema_elements = Vec::new();
    for (schema_name, tables) in schemas {
        let mut schema_element_names = Vec::new();
        for table in tables {
            let (row_type, table_type) =
                table_type_names(Some(&table.name), Some(schema_name), database);
            out.push_str(&render_row_complex_type(&row_type, &table.columns, nulls));
            if !tableforest {
                out.push_str(&render_table_complex_type(&table_type, &row_type));
            }
            schema_element_names.push((
                map_identifier(&table.name),
                if tableforest { row_type } else { table_type },
            ));
        }
        let schema_type = format!(
            "SchemaType.{}.{}",
            map_identifier(database),
            map_identifier(schema_name)
        );
        out.push_str(&format!(
            "<xsd:complexType name=\"{}\">\n  <xsd:sequence>\n",
            escape_attribute(&schema_type)
        ));
        for (name, type_name) in &schema_element_names {
            let occurrence = if tableforest {
                " minOccurs=\"0\" maxOccurs=\"unbounded\""
            } else {
                ""
            };
            out.push_str(&format!(
                "    <xsd:element name=\"{}\" type=\"{}\"{}/>\n",
                escape_attribute(name),
                escape_attribute(type_name),
                occurrence
            ));
        }
        out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
        schema_elements.push((
            map_identifier(schema_name),
            schema_type,
        ));
    }
    let catalog_type = format!("CatalogType.{}", map_identifier(database));
    out.push_str(&format!(
        "<xsd:complexType name=\"{}\">\n  <xsd:sequence>\n",
        escape_attribute(&catalog_type)
    ));
    for (name, type_name) in &schema_elements {
        out.push_str(&format!(
            "    <xsd:element name=\"{}\" type=\"{}\"/>\n",
            escape_attribute(name),
            escape_attribute(type_name)
        ));
    }
    out.push_str("  </xsd:sequence>\n</xsd:complexType>\n\n");
    out.push_str(&format!(
        "<xsd:element name=\"{}\" type=\"{}\"/>\n\n",
        escape_attribute(&map_identifier(database)),
        escape_attribute(&catalog_type)
    ));
    out.push_str("</xsd:schema>");
    out
}
