//! An in-memory SPI implementation for tests and embedded use.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rusty_catalog::Catalog;
use rusty_catalog::oid::{BOOTSTRAP_SUPERUSER, Oid};
use rusty_catalog::relation::{Attribute, RelKind};
use rusty_funcs::Registry;
use rusty_sql::ast::{
    Expr, ExprKind, FromItem, FromRelation, SelectBody, SelectItemKind, SelectStmt, Statement,
    TableConstraintKind, TypeName,
};
use rusty_sql::parse_sql;
use rusty_types::datum::Datum;

use crate::error::sqlstate;
use crate::eval::{EvalContext, eval};
use crate::parser::default_expr_name;
use crate::spi::{Spi, SpiError, SpiPlan, SpiResult, SpiSavepoint};
use crate::types::{compare, type_oid_for_name};

/// Column names and type OIDs of one source relation, plus its rows.
type SourceRows = (Vec<(String, u32)>, Vec<Vec<Datum>>);

/// One table held by [`MemorySpi`].
#[derive(Clone, Debug)]
struct Table {
    /// Catalog OID of the relation.
    oid: Oid,
    /// Column names and type OIDs.
    columns: Vec<(String, u32)>,
    /// Stored rows.
    rows: Vec<Vec<Datum>>,
}

/// An in-memory SQL engine implementing [`Spi`].
///
/// It understands a small but useful subset of SQL: `SELECT` with one table in
/// `FROM`, `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET`; `INSERT ... VALUES`;
/// `UPDATE`; `DELETE`; `CREATE TABLE`; and `DROP TABLE`. Table metadata lives in
/// a [`rusty_catalog::Catalog`] and expressions are evaluated through
/// [`rusty_funcs`]. Unsupported statements return a `0A000` error.
#[derive(Clone, Debug)]
pub struct MemorySpi {
    catalog: Catalog,
    tables: BTreeMap<String, Table>,
    snapshots: Vec<BTreeMap<String, Table>>,
    registry: Registry,
}

impl MemorySpi {
    /// Creates an empty in-memory SQL engine.
    #[must_use]
    pub fn new() -> Self {
        Self {
            catalog: Catalog::bootstrap().unwrap_or_else(|_| Catalog::new()),
            tables: BTreeMap::new(),
            snapshots: Vec::new(),
            registry: Registry::bootstrap(),
        }
    }

    /// Creates a table with the given columns, replacing any existing one.
    pub fn create_table(&mut self, name: &str, columns: &[(&str, u32)]) {
        let columns: Vec<(String, u32)> = columns
            .iter()
            .map(|(column, oid)| ((*column).to_owned(), *oid))
            .collect();
        let oid = self.ensure_relation(name, &columns).unwrap_or(Oid::INVALID);
        self.tables.insert(
            table_key(name),
            Table {
                oid,
                columns,
                rows: Vec::new(),
            },
        );
    }

    /// Appends a row to a table.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the table is unknown or the row has the
    /// wrong number of columns.
    pub fn insert_row(&mut self, name: &str, row: Vec<Datum>) -> Result<(), SpiError> {
        let table = self.table_mut(name)?;
        if row.len() != table.columns.len() {
            return Err(SpiError::new(
                sqlstate::DATATYPE_MISMATCH,
                format!(
                    "table \"{name}\" has {} columns but {} values were supplied",
                    table.columns.len(),
                    row.len()
                ),
            ));
        }
        table.rows.push(row);
        Ok(())
    }

    /// Returns the rows of a table.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the table is unknown.
    pub fn rows(&self, name: &str) -> Result<&[Vec<Datum>], SpiError> {
        Ok(&self.table(name)?.rows)
    }

    /// Returns the column names and type OIDs of a table.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the table is unknown.
    pub fn columns(&self, name: &str) -> Result<&[(String, u32)], SpiError> {
        Ok(&self.table(name)?.columns)
    }

    /// Returns the catalog OID of a table.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiError`] when the table is unknown.
    pub fn table_oid(&self, name: &str) -> Result<Oid, SpiError> {
        Ok(self.table(name)?.oid)
    }

    /// Returns the registry used to evaluate expressions.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    fn table(&self, name: &str) -> Result<&Table, SpiError> {
        self.tables.get(&table_key(name)).ok_or_else(|| {
            SpiError::new(
                "42P01",
                format!("relation \"{}\" does not exist", table_key(name)),
            )
        })
    }

    fn table_mut(&mut self, name: &str) -> Result<&mut Table, SpiError> {
        self.tables.get_mut(&table_key(name)).ok_or_else(|| {
            SpiError::new(
                "42P01",
                format!("relation \"{}\" does not exist", table_key(name)),
            )
        })
    }

    fn ensure_relation(&mut self, name: &str, columns: &[(String, u32)]) -> Result<Oid, SpiError> {
        if let Ok(relation) = self.catalog.relation(name) {
            return Ok(relation.oid);
        }
        let namespace = self
            .catalog
            .namespace("public")
            .map(|namespace| namespace.oid)
            .map_err(catalog_error)?;
        let oid = self
            .catalog
            .create_relation(namespace, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
            .map_err(catalog_error)?;
        for (index, (column, type_oid)) in columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).unwrap_or(i16::MAX);
            let attribute =
                Attribute::new(column, Oid::from(*type_oid), attnum).map_err(catalog_error)?;
            self.catalog
                .add_attribute(oid, attribute)
                .map_err(catalog_error)?;
        }
        Ok(oid)
    }

    fn run(&mut self, sql: &str, params: &[Datum]) -> Result<SpiResult, SpiError> {
        let statements = parse_sql(sql).map_err(parse_error)?;
        let mut result = SpiResult::default();
        for statement in statements {
            result = self.run_statement(&statement, params)?;
        }
        Ok(result)
    }

    fn run_statement(
        &mut self,
        statement: &Statement,
        params: &[Datum],
    ) -> Result<SpiResult, SpiError> {
        match statement {
            Statement::Select(select) => self.run_select(select, params),
            Statement::Insert(insert) => self.run_insert(insert, params),
            Statement::Update(update) => self.run_update(update, params),
            Statement::Delete(delete) => self.run_delete(delete, params),
            Statement::CreateTable(create) => self.run_create_table(create),
            Statement::Drop(drop) => self.run_drop(drop),
            Statement::Transaction(_) => Err(SpiError::new(
                sqlstate::INVALID_TRANSACTION_TERMINATION,
                "invalid transaction termination",
            )),
            Statement::Empty(_) => Ok(SpiResult::new(Vec::new(), "")),
            other => Err(SpiError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                format!(
                    "statement is not supported by the in-memory SPI: {}",
                    statement_name(other)
                ),
            )),
        }
    }

    fn run_select(&mut self, select: &SelectStmt, params: &[Datum]) -> Result<SpiResult, SpiError> {
        let simple = match &select.body {
            SelectBody::Simple(simple) => simple,
            SelectBody::SetOp(_) | SelectBody::Nested(_) | SelectBody::Values { .. } => {
                return Err(SpiError::new(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set operations, VALUES and nested queries are not supported by the in-memory SPI",
                ));
            }
        };
        let (columns, source_rows) = self.source_rows(&simple.from)?;
        let qualifier = single_table_qualifier(&simple.from);
        let output_columns: Vec<String> = simple
            .targets
            .iter()
            .flat_map(|item| match &item.kind {
                SelectItemKind::Expr(expr) => vec![
                    item.alias
                        .as_ref()
                        .map(|alias| alias.value.clone())
                        .or_else(|| default_expr_name(expr))
                        .unwrap_or_else(|| "?column?".to_owned()),
                ],
                SelectItemKind::Wildcard { .. } => {
                    columns.iter().map(|(name, _)| name.clone()).collect()
                }
            })
            .collect();
        let output_types: Vec<u32> = simple
            .targets
            .iter()
            .flat_map(|item| match &item.kind {
                SelectItemKind::Expr(_) => vec![rusty_types::oid::OID_INVALID],
                SelectItemKind::Wildcard { .. } => columns.iter().map(|(_, oid)| *oid).collect(),
            })
            .collect();

        let mut projected: Vec<(Vec<Datum>, Vec<Datum>)> = Vec::new();
        for row in &source_rows {
            let mut context = RowContext {
                columns: &columns,
                values: row,
                qualifier: qualifier.as_deref(),
                params,
                registry: &self.registry,
            };
            if let Some(predicate) = &simple.selection {
                if !crate::types::as_bool_or_false(&eval(predicate, &mut context)?)? {
                    continue;
                }
            }
            let output = self.project(&simple.targets, &mut context)?;
            let mut keys = Vec::with_capacity(select.order_by.len());
            for item in &select.order_by {
                let value = match eval(&item.expr, &mut context) {
                    Ok(value) => value,
                    Err(error) => match output_alias(&item.expr, &simple.targets, &output) {
                        Some(value) => value,
                        None => return Err(error.into()),
                    },
                };
                keys.push(value);
            }
            projected.push((output, keys));
        }

        if simple.distinct.is_some() {
            let mut unique: Vec<Vec<Datum>> = Vec::new();
            projected.retain(|(row, _)| {
                if unique.contains(row) {
                    false
                } else {
                    unique.push(row.clone());
                    true
                }
            });
        }

        if !select.order_by.is_empty() {
            let directions: Vec<(bool, bool)> = select
                .order_by
                .iter()
                .map(|item| {
                    let ascending = !matches!(item.order, Some(rusty_sql::ast::SortOrder::Desc));
                    let nulls_first = match item.nulls {
                        Some(rusty_sql::ast::NullsOrder::First) => true,
                        Some(rusty_sql::ast::NullsOrder::Last) => false,
                        None => !ascending,
                    };
                    (ascending, nulls_first)
                })
                .collect();
            let registry = &self.registry;
            projected.sort_by(|(_, left), (_, right)| {
                for (index, (ascending, nulls_first)) in directions.iter().enumerate() {
                    let order = compare(
                        registry,
                        left.get(index).unwrap_or(&Datum::Null),
                        right.get(index).unwrap_or(&Datum::Null),
                    )
                    .ok()
                    .flatten();
                    let order = match order {
                        Some(order) => order,
                        None => {
                            let left_null = left.get(index).is_none_or(Datum::is_null);
                            let right_null = right.get(index).is_none_or(Datum::is_null);
                            match (left_null, right_null) {
                                (true, true) => Ordering::Equal,
                                (true, false) => {
                                    if *nulls_first {
                                        Ordering::Less
                                    } else {
                                        Ordering::Greater
                                    }
                                }
                                (false, true) => {
                                    if *nulls_first {
                                        Ordering::Greater
                                    } else {
                                        Ordering::Less
                                    }
                                }
                                (false, false) => Ordering::Equal,
                            }
                        }
                    };
                    let order = if *ascending { order } else { order.reverse() };
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                Ordering::Equal
            });
        }

        let mut empty = EmptyContext {
            params,
            registry: &self.registry,
        };
        let offset = match &select.offset {
            Some(expr) => {
                usize::try_from(crate::types::as_i64(&eval(expr, &mut empty)?)?).unwrap_or(0)
            }
            None => 0,
        };
        let limit = match &select.limit {
            Some(expr) => {
                Some(usize::try_from(crate::types::as_i64(&eval(expr, &mut empty)?)?).unwrap_or(0))
            }
            None => None,
        };
        let rows: Vec<Vec<Datum>> = projected
            .into_iter()
            .map(|(row, _)| row)
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .collect();
        let tag = format!("SELECT {}", rows.len());
        Ok(SpiResult::new(rows, tag)
            .with_columns(output_columns)
            .with_column_types(output_types))
    }

    fn project(
        &self,
        targets: &[rusty_sql::ast::SelectItem],
        context: &mut RowContext<'_>,
    ) -> Result<Vec<Datum>, SpiError> {
        let mut output = Vec::new();
        for item in targets {
            match &item.kind {
                SelectItemKind::Expr(expr) => output.push(eval(expr, context)?),
                SelectItemKind::Wildcard { .. } => output.extend(context.values.iter().cloned()),
            }
        }
        Ok(output)
    }

    fn source_rows(&self, from: &[FromItem]) -> Result<SourceRows, SpiError> {
        match from {
            [] => Ok((Vec::new(), vec![Vec::new()])),
            [item] => {
                if !item.joins.is_empty() {
                    return Err(SpiError::new(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "joins are not supported by the in-memory SPI",
                    ));
                }
                let name = match &item.relation {
                    FromRelation::Table { name, .. } => name
                        .last()
                        .map(|ident| ident.value.clone())
                        .unwrap_or_default(),
                    FromRelation::Subquery { .. }
                    | FromRelation::Function { .. }
                    | FromRelation::TableSample { .. }
                    | FromRelation::RowsFrom { .. }
                    | FromRelation::Join { .. } => {
                        return Err(SpiError::new(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "subqueries and functions in FROM are not supported by the in-memory SPI",
                        ));
                    }
                };
                let table = self.table(&name)?;
                Ok((table.columns.clone(), table.rows.clone()))
            }
            _ => Err(SpiError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "multiple FROM items are not supported by the in-memory SPI",
            )),
        }
    }

    fn run_insert(
        &mut self,
        insert: &rusty_sql::ast::InsertStmt,
        params: &[Datum],
    ) -> Result<SpiResult, SpiError> {
        let name = insert
            .table
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let values = match &insert.source {
            rusty_sql::ast::InsertSource::Values(values) => values.clone(),
            _ => {
                return Err(SpiError::new(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "only INSERT ... VALUES is supported by the in-memory SPI",
                ));
            }
        };
        let registry = &self.registry;
        let mut empty = EmptyContext { params, registry };
        let mut new_rows = Vec::new();
        for row in &values {
            let mut evaluated = Vec::with_capacity(row.len());
            for expr in row {
                evaluated.push(eval(expr, &mut empty)?);
            }
            new_rows.push(evaluated);
        }
        let table = self.table_mut(&name)?;
        let mut inserted = 0u64;
        for mut row in new_rows {
            if row.len() != table.columns.len() {
                return Err(SpiError::new(
                    sqlstate::DATATYPE_MISMATCH,
                    format!(
                        "INSERT has more expressions than target columns in relation \"{name}\""
                    ),
                ));
            }
            for (value, (_, type_oid)) in row.iter_mut().zip(&table.columns) {
                *value = crate::types::coerce(value, *type_oid)?;
            }
            table.rows.push(row);
            inserted += 1;
        }
        Ok(SpiResult::new(Vec::new(), format!("INSERT 0 {inserted}")))
    }

    fn run_update(
        &mut self,
        update: &rusty_sql::ast::UpdateStmt,
        params: &[Datum],
    ) -> Result<SpiResult, SpiError> {
        let name = update
            .table
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let registry = self.registry.clone();
        let table = self.table_mut(&name)?;
        let columns = table.columns.clone();
        let mut updated = 0u64;
        for row in &mut table.rows {
            let mut context = RowContext {
                columns: &columns,
                values: row.as_slice(),
                qualifier: None,
                params,
                registry: &registry,
            };
            if let Some(predicate) = &update.selection {
                if !crate::types::as_bool_or_false(&eval(predicate, &mut context)?)? {
                    continue;
                }
            }
            let mut changes = Vec::with_capacity(update.assignments.len());
            for assignment in &update.assignments {
                let column = assignment
                    .target
                    .last()
                    .map(|ident| ident.value.clone())
                    .unwrap_or_default();
                let value = eval(&assignment.value, &mut context)?;
                let index = columns
                    .iter()
                    .position(|(name, _)| *name == column)
                    .ok_or_else(|| {
                        SpiError::new(
                            "42703",
                            format!("column \"{column}\" of relation \"{name}\" does not exist"),
                        )
                    })?;
                changes.push((index, value));
            }
            for (index, value) in changes {
                let target = columns.get(index).map(|(_, oid)| *oid).unwrap_or_default();
                row[index] = crate::types::coerce(&value, target)?;
            }
            updated += 1;
        }
        Ok(SpiResult::new(Vec::new(), format!("UPDATE {updated}")))
    }

    fn run_delete(
        &mut self,
        delete: &rusty_sql::ast::DeleteStmt,
        params: &[Datum],
    ) -> Result<SpiResult, SpiError> {
        let name = delete
            .table
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let registry = self.registry.clone();
        let table = self.table_mut(&name)?;
        let columns = table.columns.clone();
        let mut kept = Vec::with_capacity(table.rows.len());
        let mut deleted = 0u64;
        for row in std::mem::take(&mut table.rows) {
            let mut context = RowContext {
                columns: &columns,
                values: row.as_slice(),
                qualifier: None,
                params,
                registry: &registry,
            };
            let matches = match &delete.selection {
                Some(predicate) => crate::types::as_bool_or_false(&eval(predicate, &mut context)?)?,
                None => true,
            };
            if matches {
                deleted += 1;
            } else {
                kept.push(row);
            }
        }
        table.rows = kept;
        Ok(SpiResult::new(Vec::new(), format!("DELETE {deleted}")))
    }

    fn run_create_table(
        &mut self,
        create: &rusty_sql::ast::CreateTableStmt,
    ) -> Result<SpiResult, SpiError> {
        let name = create
            .name
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let key = table_key(&name);
        if self.tables.contains_key(&key) {
            if create.if_not_exists {
                return Ok(SpiResult::new(Vec::new(), "CREATE TABLE"));
            }
            return Err(SpiError::new(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        let mut columns = Vec::with_capacity(create.columns.len());
        let mut not_null = Vec::new();
        for column in &create.columns {
            columns.push((
                column.name.value.clone(),
                type_oid_for_type_name(&column.type_name),
            ));
            if column.constraints.iter().any(|constraint| {
                matches!(
                    constraint.kind,
                    rusty_sql::ast::ColumnConstraintKind::NotNull
                )
            }) {
                not_null.push(column.name.value.clone());
            }
        }
        for constraint in &create.constraints {
            if let TableConstraintKind::PrimaryKey(names) = &constraint.kind {
                for name in names {
                    if !not_null.contains(&name.value) {
                        not_null.push(name.value.clone());
                    }
                }
            }
        }
        let oid = self.ensure_relation(&name, &columns)?;
        self.tables.insert(
            key,
            Table {
                oid,
                columns,
                rows: Vec::new(),
            },
        );
        let _ = not_null;
        Ok(SpiResult::new(Vec::new(), "CREATE TABLE"))
    }

    fn run_drop(&mut self, drop: &rusty_sql::ast::DropStmt) -> Result<SpiResult, SpiError> {
        let mut tag = "DROP TABLE";
        for name in &drop.names {
            let name = name
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            if self.tables.remove(&table_key(&name)).is_none() {
                if drop.if_exists {
                    continue;
                }
                return Err(SpiError::new(
                    "42P01",
                    format!("table \"{name}\" does not exist"),
                ));
            }
            tag = "DROP TABLE";
        }
        Ok(SpiResult::new(Vec::new(), tag))
    }
}

impl Default for MemorySpi {
    fn default() -> Self {
        Self::new()
    }
}

impl Spi for MemorySpi {
    fn prepare(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiError> {
        Ok(SpiPlan::new(sql.to_owned(), param_types.to_vec()))
    }

    fn execute(&mut self, plan: &SpiPlan, params: &[Datum]) -> Result<SpiResult, SpiError> {
        self.run(&plan.sql, params)
    }

    fn savepoint(&mut self) -> SpiSavepoint {
        self.snapshots.push(self.tables.clone());
        SpiSavepoint(self.snapshots.len() as u64)
    }

    fn rollback_to(&mut self, savepoint: SpiSavepoint) {
        let index = usize::try_from(savepoint.0).unwrap_or(0);
        if index == 0 || index > self.snapshots.len() {
            return;
        }
        if let Some(tables) = self.snapshots.get(index - 1) {
            self.tables = tables.clone();
        }
    }

    fn release(&mut self, savepoint: SpiSavepoint) {
        let index = usize::try_from(savepoint.0).unwrap_or(0);
        if index == 0 || index > self.snapshots.len() {
            return;
        }
        self.snapshots.truncate(index - 1);
    }

    fn commit(&mut self) -> Result<(), SpiError> {
        self.snapshots.clear();
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), SpiError> {
        if let Some(tables) = self.snapshots.first() {
            self.tables = tables.clone();
        }
        self.snapshots.clear();
        Ok(())
    }
}

/// A row of a table exposed to expression evaluation.
struct RowContext<'a> {
    columns: &'a [(String, u32)],
    values: &'a [Datum],
    qualifier: Option<&'a str>,
    params: &'a [Datum],
    registry: &'a Registry,
}

impl EvalContext for RowContext<'_> {
    fn lookup(&self, parts: &[String]) -> Option<Datum> {
        let name = match parts {
            [name] => name,
            [qualifier, name] => {
                if Some(qualifier.as_str()) != self.qualifier && self.qualifier.is_some() {
                    return None;
                }
                name
            }
            _ => return None,
        };
        self.columns
            .iter()
            .position(|(column, _)| column == name)
            .and_then(|index| self.values.get(index).cloned())
    }

    fn parameter(&self, index: u32) -> Option<Datum> {
        index
            .checked_sub(1)
            .and_then(|index| self.params.get(index as usize))
            .cloned()
    }

    fn registry(&self) -> &Registry {
        self.registry
    }
}

/// An evaluation context with no columns.
struct EmptyContext<'a> {
    params: &'a [Datum],
    registry: &'a Registry,
}

impl EvalContext for EmptyContext<'_> {
    fn lookup(&self, parts: &[String]) -> Option<Datum> {
        let _ = parts;
        None
    }

    fn parameter(&self, index: u32) -> Option<Datum> {
        index
            .checked_sub(1)
            .and_then(|index| self.params.get(index as usize))
            .cloned()
    }

    fn registry(&self) -> &Registry {
        self.registry
    }
}

/// Returns the qualifier of the single table in `FROM`, if any.
fn single_table_qualifier(from: &[FromItem]) -> Option<String> {
    let item = from.first()?;
    if from.len() != 1 {
        return None;
    }
    match &item.relation {
        FromRelation::Table { name, alias, .. } => Some(
            alias
                .as_ref()
                .map(|alias| alias.name.value.clone())
                .or_else(|| name.last().map(|ident| ident.value.clone()))
                .unwrap_or_default(),
        ),
        FromRelation::Subquery { .. }
        | FromRelation::Function { .. }
        | FromRelation::TableSample { .. }
        | FromRelation::RowsFrom { .. }
        | FromRelation::Join { .. } => None,
    }
}

/// Finds the projected value of an `ORDER BY` expression that names an
/// output alias.
fn output_alias(
    expr: &Expr,
    targets: &[rusty_sql::ast::SelectItem],
    output: &[Datum],
) -> Option<Datum> {
    let name = match &expr.kind {
        ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
            reference.parts[0].value.clone()
        }
        _ => return None,
    };
    targets
        .iter()
        .position(|item| item.alias.as_ref().is_some_and(|alias| alias.value == name))
        .and_then(|index| output.get(index).cloned())
}

/// Normalizes a table name the way the catalog folds unquoted identifiers.
fn table_key(name: &str) -> String {
    rusty_catalog::Ident::unquoted(name)
        .map(rusty_catalog::Ident::into_string)
        .unwrap_or_else(|_| name.to_owned())
}

/// Resolves a parsed type name to a type OID.
fn type_oid_for_type_name(type_name: &TypeName) -> u32 {
    type_oid_for_name(&type_name.words.join(" "))
}

/// Converts a SQL parse error to a SPI error.
fn parse_error(error: rusty_sql::ParseError) -> SpiError {
    SpiError::new(
        sqlstate::SYNTAX_ERROR,
        format!("{error} at position {}", error.position),
    )
}

/// Converts a catalog error to a SPI error.
fn catalog_error(error: rusty_catalog::CatalogError) -> SpiError {
    use rusty_catalog::CatalogError;

    let code = match error {
        CatalogError::NotFound(_) => "42704",
        CatalogError::Duplicate(_) => "42710",
        CatalogError::InvalidName(_) => "42602",
        CatalogError::PermissionDenied(_) => "42501",
        CatalogError::OutOfOids => "54000",
        CatalogError::InvalidOperation(_) => "0A000",
        CatalogError::Blocked { .. } => "2BP01",
        CatalogError::DependencyCycle(_) => "XX000",
        CatalogError::Corrupt(_) => "XX001",
        CatalogError::Storage(_) => "58030",
    };
    SpiError::new(code, error.to_string())
}

/// A human-readable name for a parsed statement.
fn statement_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::Drop(_) => "DROP",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::Truncate(_) => "TRUNCATE",
        Statement::Transaction(_) => "transaction control",
        Statement::Set(_) => "SET",
        Statement::Show(_) => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Copy(_) => "COPY",
        Statement::Prepare(_) => "PREPARE",
        Statement::Execute(_) => "EXECUTE",
        Statement::Deallocate(_) => "DEALLOCATE",
        Statement::Vacuum(_) => "VACUUM",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Comment(_) => "COMMENT",
        Statement::Empty(_) => "empty",
        _ => "utility",
    }
}
