//! Catalog discovery and table data reads over a client connection.
//!
//! [`Snapshot`] opens a `REPEATABLE READ` transaction and keeps it open while
//! the catalog and the table data are read, so every query sees the same
//! snapshot. The transaction is committed by [`Snapshot::finish`].

use std::collections::BTreeMap;

use rusty_client::{Client, QueryResult};

use crate::DumpError;
use crate::catalog::{
    Catalog, Column, CompositeField, Constraint, ConstraintKind, Database, Domain, Extension,
    Function, FunctionKind, Identity, Index, OwnedBy, Relation, RelationKind, Schema, Sequence,
    SequenceParameters, SerialKind, Trigger, Type, TypeKind,
};
use crate::quote::{qualified_name, quote_ident};

/// A connection holding a consistent snapshot open.
#[derive(Debug)]
pub struct Snapshot {
    client: Client,
}

/// Table rows read for a data block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableData {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Column names in the order of `rows`.
    pub columns: Vec<String>,
    /// Type OIDs in the order of `rows`.
    pub type_oids: Vec<i32>,
    /// Rows in text format; `None` is SQL NULL.
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
}

impl TableData {
    /// The schema-qualified, quoted table name.
    pub fn qualified_name(&self) -> String {
        qualified_name(&self.schema, &self.table)
    }
}

impl Snapshot {
    /// Opens the snapshot transaction on `client`.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction statement.
    pub fn begin(mut client: Client) -> Result<Self, DumpError> {
        client.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        // An empty search path makes the server's deparse functions emit
        // schema-qualified names, which is what a restore with an empty
        // search path needs.
        client.simple_query("SELECT pg_catalog.set_config('search_path', '', false)")?;
        Ok(Self { client })
    }

    /// The underlying client.
    pub fn client(&mut self) -> &mut Client {
        &mut self.client
    }

    /// Reads the whole catalog inside the snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error for a failed catalog query or an unexpected result
    /// shape.
    pub fn discover(&mut self) -> Result<Catalog, DumpError> {
        let mut catalog = Catalog {
            database: self.database()?,
            schemas: self.schemas()?,
            extensions: self.extensions()?,
            types: self.types()?,
            sequences: self.sequences()?,
            relations: self.relations()?,
            functions: self.functions()?,
            triggers: self.triggers()?,
        };
        self.attach_columns(&mut catalog)?;
        self.attach_constraints(&mut catalog)?;
        self.attach_indexes(&mut catalog)?;
        self.read_sequence_values(&mut catalog)?;
        Ok(catalog)
    }

    /// Reads the rows of `relation` for a data block.
    ///
    /// Returns `None` when the relation cannot hold data or has no columns
    /// that accept data.
    ///
    /// # Errors
    ///
    /// Returns an error if the `SELECT` fails.
    pub fn copy_table(&mut self, relation: &Relation) -> Result<Option<TableData>, DumpError> {
        if !relation.has_data() {
            return Ok(None);
        }
        let columns: Vec<&Column> = relation
            .columns
            .iter()
            .filter(|column| column.insertable())
            .collect();
        if columns.is_empty() {
            return Ok(None);
        }
        let column_list = columns
            .iter()
            .map(|column| quote_ident(&column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let qualified = relation.qualified_name();
        let from = if relation.kind == RelationKind::MaterializedView {
            qualified
        } else {
            format!("ONLY {qualified}")
        };
        let sql = format!("SELECT {column_list} FROM {from}");
        let result = query_result(&mut self.client, &sql)?;
        Ok(Some(TableData {
            schema: relation.schema.clone(),
            table: relation.name.clone(),
            columns: columns.iter().map(|column| column.name.clone()).collect(),
            type_oids: result
                .columns
                .iter()
                .map(|column| column.type_oid)
                .collect(),
            rows: result.rows,
        }))
    }

    /// Commits the snapshot and closes the connection.
    ///
    /// # Errors
    ///
    /// Returns an error if `COMMIT` or the connection shutdown fails.
    pub fn finish(mut self) -> Result<(), DumpError> {
        self.client.simple_query("COMMIT")?;
        self.client.close()?;
        Ok(())
    }

    /// Rolls the transaction back and closes the connection.
    ///
    /// # Errors
    ///
    /// Returns an error if `ROLLBACK` or the connection shutdown fails.
    pub fn abandon(mut self) -> Result<(), DumpError> {
        self.client.simple_query("ROLLBACK")?;
        self.client.close()?;
        Ok(())
    }

    fn database(&mut self) -> Result<Database, DumpError> {
        let rows = Rows::fetch(&mut self.client, DATABASE_SQL)?;
        let row = rows.first()?;
        Ok(Database {
            name: rows.text(row, "name")?.to_owned(),
            encoding: rows.text(row, "encoding")?.to_owned(),
            owner: rows.text(row, "owner")?.to_owned(),
            acl: split_acl(rows.text(row, "acl")?),
            comment: none_if_empty(rows.text(row, "comment")?),
            collate: rows.text(row, "collate")?.to_owned(),
            ctype: rows.text(row, "ctype")?.to_owned(),
        })
    }

    fn schemas(&mut self) -> Result<Vec<Schema>, DumpError> {
        let rows = Rows::fetch(&mut self.client, SCHEMAS_SQL)?;
        let mut schemas = Vec::new();
        for row in &rows.rows {
            schemas.push(Schema {
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
            });
        }
        Ok(schemas)
    }

    fn extensions(&mut self) -> Result<Vec<Extension>, DumpError> {
        let rows = Rows::fetch(&mut self.client, EXTENSIONS_SQL)?;
        let mut extensions = Vec::new();
        for row in &rows.rows {
            extensions.push(Extension {
                name: rows.text(row, "name")?.to_owned(),
                schema: rows.text(row, "schema")?.to_owned(),
                comment: none_if_empty(rows.text(row, "comment")?),
            });
        }
        Ok(extensions)
    }

    fn types(&mut self) -> Result<Vec<Type>, DumpError> {
        let mut types = Vec::new();

        let rows = Rows::fetch(&mut self.client, ENUM_TYPES_SQL)?;
        for row in &rows.rows {
            let labels = rows
                .text(row, "labels")?
                .split('\n')
                .map(str::to_owned)
                .collect();
            types.push(Type {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                kind: TypeKind::Enum(labels),
            });
        }

        let rows = Rows::fetch(&mut self.client, COMPOSITE_TYPES_SQL)?;
        for row in &rows.rows {
            types.push(Type {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                kind: TypeKind::Composite(Vec::new()),
            });
        }
        let rows = Rows::fetch(&mut self.client, COMPOSITE_FIELDS_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let name = rows.text(row, "name")?;
            if let Some(entry) = types
                .iter_mut()
                .find(|entry| entry.schema == schema && entry.name == name)
            {
                if let TypeKind::Composite(fields) = &mut entry.kind {
                    fields.push(CompositeField {
                        name: rows.text(row, "field")?.to_owned(),
                        type_name: rows.text(row, "type_name")?.to_owned(),
                    });
                }
            }
        }

        let rows = Rows::fetch(&mut self.client, DOMAIN_TYPES_SQL)?;
        for row in &rows.rows {
            types.push(Type {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                kind: TypeKind::Domain(Domain {
                    base_type: rows.text(row, "base_type")?.to_owned(),
                    not_null: rows.boolean(row, "not_null")?,
                    default: none_if_empty(rows.text(row, "default_expr")?),
                    constraints: Vec::new(),
                }),
            });
        }
        let rows = Rows::fetch(&mut self.client, DOMAIN_CONSTRAINTS_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let name = rows.text(row, "name")?;
            if let Some(entry) = types
                .iter_mut()
                .find(|entry| entry.schema == schema && entry.name == name)
            {
                if let TypeKind::Domain(domain) = &mut entry.kind {
                    domain.constraints.push(Constraint {
                        name: rows.text(row, "constraint_name")?.to_owned(),
                        kind: ConstraintKind::Check,
                        definition: rows.text(row, "definition")?.to_owned(),
                        comment: none_if_empty(rows.text(row, "comment")?),
                        referenced_table: None,
                    });
                }
            }
        }

        types.sort_by_key(|entry| entry.oid);
        Ok(types)
    }

    fn sequences(&mut self) -> Result<Vec<Sequence>, DumpError> {
        let rows = Rows::fetch(&mut self.client, SEQUENCES_SQL)?;
        let mut sequences = Vec::new();
        for row in &rows.rows {
            let last_value = rows.i64_opt(row, "last_value")?;
            let owned_by = match (
                rows.text(row, "owned_by_schema")?,
                rows.text(row, "owned_by_table")?,
                rows.text(row, "owned_by_column")?,
            ) {
                ("", _, _) | (_, "", _) | (_, _, "") => None,
                (schema, table, column) => Some(OwnedBy {
                    schema: schema.to_owned(),
                    table: table.to_owned(),
                    column: column.to_owned(),
                }),
            };
            sequences.push(Sequence {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                parameters: SequenceParameters {
                    start: rows.i64(row, "start")?,
                    increment: rows.i64(row, "increment")?,
                    min: rows.i64(row, "min")?,
                    max: rows.i64(row, "max")?,
                    cache: rows.i64(row, "cache")?,
                    cycle: rows.boolean(row, "cycle")?,
                },
                last_value,
                is_called: last_value.is_some(),
                owned_by,
            });
        }
        Ok(sequences)
    }

    fn relations(&mut self) -> Result<Vec<Relation>, DumpError> {
        let rows = Rows::fetch(&mut self.client, RELATIONS_SQL)?;
        let mut relations = Vec::new();
        for row in &rows.rows {
            let parent_schema = rows.text(row, "parent_schema")?;
            let parent_table = rows.text(row, "parent_table")?;
            let partition_parent = if parent_schema.is_empty() || parent_table.is_empty() {
                None
            } else {
                Some(qualified_name(parent_schema, parent_table))
            };
            let kind = match rows.text(row, "relkind")? {
                "r" => RelationKind::Table,
                "p" => RelationKind::PartitionedTable,
                "f" => RelationKind::ForeignTable,
                "v" => RelationKind::View,
                "m" => RelationKind::MaterializedView,
                other => {
                    return Err(DumpError::Catalog(format!(
                        "unexpected relation kind {other:?}"
                    )));
                }
            };
            relations.push(Relation {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                kind,
                columns: Vec::new(),
                constraints: Vec::new(),
                indexes: Vec::new(),
                definition: none_if_empty(rows.text(row, "definition")?),
                partition_parent,
                partition_bound: none_if_empty(rows.text(row, "partition_bound")?),
                partition_key: none_if_empty(rows.text(row, "partition_key")?),
                foreign_server: none_if_empty(rows.text(row, "foreign_server")?),
            });
        }
        Ok(relations)
    }

    fn functions(&mut self) -> Result<Vec<Function>, DumpError> {
        let rows = Rows::fetch(&mut self.client, FUNCTIONS_SQL)?;
        let mut functions = Vec::new();
        for row in &rows.rows {
            functions.push(Function {
                oid: rows.oid(row, "oid")?,
                schema: rows.text(row, "schema")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                arguments: rows.text(row, "arguments")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                definition: rows.text(row, "definition")?.to_owned(),
                kind: match rows.text(row, "kind")? {
                    "p" => FunctionKind::Procedure,
                    _ => FunctionKind::Function,
                },
            });
        }
        Ok(functions)
    }

    fn triggers(&mut self) -> Result<Vec<Trigger>, DumpError> {
        let rows = Rows::fetch(&mut self.client, TRIGGERS_SQL)?;
        let mut triggers = Vec::new();
        for row in &rows.rows {
            triggers.push(Trigger {
                schema: rows.text(row, "schema")?.to_owned(),
                table: rows.text(row, "table_name")?.to_owned(),
                name: rows.text(row, "name")?.to_owned(),
                definition: rows.text(row, "definition")?.to_owned(),
                comment: none_if_empty(rows.text(row, "comment")?),
            });
        }
        Ok(triggers)
    }

    fn attach_columns(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let rows = Rows::fetch(&mut self.client, COLUMNS_SQL)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let key = (
                rows.text(row, "schema")?.to_owned(),
                rows.text(row, "table_name")?.to_owned(),
            );
            let Some(&index) = positions.get(&key) else {
                continue;
            };
            let type_name = rows.text(row, "type_name")?.to_owned();
            let identity = match rows.text(row, "identity")? {
                "a" => Identity::Always,
                "d" => Identity::ByDefault,
                _ => Identity::None,
            };
            let generated = match rows.text(row, "generated")? {
                "" => None,
                _ => none_if_empty(rows.text(row, "default_expr")?),
            };
            let default = if identity != Identity::None || generated.is_some() {
                None
            } else {
                none_if_empty(rows.text(row, "default_expr")?)
            };
            let serial =
                if identity == Identity::None && !rows.text(row, "serial_sequence")?.is_empty() {
                    match type_name.as_str() {
                        "smallint" => Some(SerialKind::Small),
                        "integer" => Some(SerialKind::Regular),
                        "bigint" => Some(SerialKind::Big),
                        _ => None,
                    }
                } else {
                    None
                };
            catalog.relations[index].columns.push(Column {
                name: rows.text(row, "name")?.to_owned(),
                type_name,
                not_null: rows.boolean(row, "not_null")?,
                default,
                identity,
                generated,
                comment: none_if_empty(rows.text(row, "comment")?),
                serial,
            });
        }
        Ok(())
    }

    fn attach_constraints(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let rows = Rows::fetch(&mut self.client, CONSTRAINTS_SQL)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let key = (
                rows.text(row, "schema")?.to_owned(),
                rows.text(row, "table_name")?.to_owned(),
            );
            let Some(&index) = positions.get(&key) else {
                continue;
            };
            let kind = match rows.text(row, "kind")? {
                "p" => ConstraintKind::PrimaryKey,
                "u" => ConstraintKind::Unique,
                "f" => ConstraintKind::ForeignKey,
                "c" => ConstraintKind::Check,
                "x" => ConstraintKind::Exclusion,
                other => {
                    return Err(DumpError::Catalog(format!(
                        "unexpected constraint kind {other:?}"
                    )));
                }
            };
            let referenced = rows.text(row, "referenced_table")?;
            catalog.relations[index].constraints.push(Constraint {
                name: rows.text(row, "name")?.to_owned(),
                kind,
                definition: rows.text(row, "definition")?.to_owned(),
                comment: none_if_empty(rows.text(row, "comment")?),
                referenced_table: none_if_empty(referenced),
            });
        }
        Ok(())
    }

    fn attach_indexes(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let rows = Rows::fetch(&mut self.client, INDEXES_SQL)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let key = (
                rows.text(row, "schema")?.to_owned(),
                rows.text(row, "table_name")?.to_owned(),
            );
            let Some(&index) = positions.get(&key) else {
                continue;
            };
            catalog.relations[index].indexes.push(Index {
                name: rows.text(row, "name")?.to_owned(),
                definition: rows.text(row, "definition")?.to_owned(),
                comment: none_if_empty(rows.text(row, "comment")?),
                owner: rows.text(row, "owner")?.to_owned(),
            });
        }
        Ok(())
    }

    fn read_sequence_values(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        if catalog.sequences.is_empty() {
            return Ok(());
        }
        self.client
            .simple_query("SAVEPOINT rusty_sequence_values")?;
        for sequence in &mut catalog.sequences {
            let sql = format!(
                "SELECT last_value, is_called FROM {}",
                sequence.qualified_name()
            );
            match self.client.simple_query(&sql) {
                Ok(results) => {
                    if let Some(row) = results
                        .into_iter()
                        .last()
                        .and_then(|result| result.rows.into_iter().next())
                    {
                        if let Some(value) = row.first().and_then(|value| value.as_deref()) {
                            if let Ok(text) = std::str::from_utf8(value) {
                                sequence.last_value = text.parse().ok();
                            }
                        }
                        sequence.is_called = row
                            .get(1)
                            .and_then(|value| value.as_deref())
                            .is_some_and(|value| value == b"t");
                    }
                }
                Err(_) => {
                    self.client
                        .simple_query("ROLLBACK TO SAVEPOINT rusty_sequence_values")?;
                }
            }
        }
        self.client
            .simple_query("RELEASE SAVEPOINT rusty_sequence_values")?;
        Ok(())
    }
}

fn split_acl(acl: &str) -> Vec<String> {
    acl.split_whitespace().map(str::to_owned).collect()
}

fn none_if_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn query_result(client: &mut Client, sql: &str) -> Result<QueryResult, DumpError> {
    let results = client.simple_query(sql)?;
    results
        .into_iter()
        .last()
        .ok_or_else(|| DumpError::Catalog("query returned no result".to_owned()))
}

struct Rows {
    index: BTreeMap<String, usize>,
    rows: Vec<Vec<Option<String>>>,
}

impl Rows {
    fn fetch(client: &mut Client, sql: &str) -> Result<Self, DumpError> {
        let result = query_result(client, sql)?;
        let index = result
            .columns
            .iter()
            .enumerate()
            .map(|(position, column)| (column.name.clone(), position))
            .collect();
        let rows = result
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|value| value.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
                    .collect()
            })
            .collect();
        Ok(Self { index, rows })
    }

    fn first(&self) -> Result<&[Option<String>], DumpError> {
        self.rows
            .first()
            .map(Vec::as_slice)
            .ok_or_else(|| DumpError::Catalog("catalog query returned no rows".to_owned()))
    }

    fn text<'a>(&self, row: &'a [Option<String>], name: &str) -> Result<&'a str, DumpError> {
        let position = *self
            .index
            .get(name)
            .ok_or_else(|| DumpError::Catalog(format!("missing column {name}")))?;
        Ok(row
            .get(position)
            .and_then(|value| value.as_deref())
            .unwrap_or(""))
    }

    fn boolean(&self, row: &[Option<String>], name: &str) -> Result<bool, DumpError> {
        Ok(matches!(self.text(row, name)?, "t" | "true"))
    }

    fn i64(&self, row: &[Option<String>], name: &str) -> Result<i64, DumpError> {
        let value = self.text(row, name)?;
        value
            .parse()
            .map_err(|_| DumpError::Catalog(format!("column {name} is not an integer: {value:?}")))
    }

    fn i64_opt(&self, row: &[Option<String>], name: &str) -> Result<Option<i64>, DumpError> {
        match self.text(row, name)? {
            "" => Ok(None),
            value => value.parse().map(Some).map_err(|_| {
                DumpError::Catalog(format!("column {name} is not an integer: {value:?}"))
            }),
        }
    }

    fn oid(&self, row: &[Option<String>], name: &str) -> Result<u32, DumpError> {
        let value = self.text(row, name)?;
        value
            .parse()
            .map_err(|_| DumpError::Catalog(format!("column {name} is not an OID: {value:?}")))
    }
}

const DATABASE_SQL: &str = r#"
SELECT d.datname AS name,
       pg_encoding_to_char(d.encoding) AS encoding,
       pg_get_userbyid(d.datdba) AS owner,
       coalesce(array_to_string(d.datacl, ' '), '') AS acl,
       coalesce(shobj_description(d.oid, 'pg_database'), '') AS comment,
       d.datcollate AS collate,
       d.datctype AS ctype
FROM pg_catalog.pg_database d
WHERE d.datname = pg_catalog.current_database()
"#;

const SCHEMAS_SQL: &str = r#"
SELECT n.nspname AS name,
       pg_get_userbyid(n.nspowner) AS owner,
       coalesce(array_to_string(n.nspacl, ' '), '') AS acl,
       coalesce(obj_description(n.oid, 'pg_namespace'), '') AS comment
FROM pg_catalog.pg_namespace n
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname
"#;

const EXTENSIONS_SQL: &str = r#"
SELECT e.extname AS name,
       n.nspname AS schema,
       coalesce(obj_description(e.oid, 'pg_extension'), '') AS comment
FROM pg_catalog.pg_extension e
JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
WHERE e.extname <> 'plpgsql'
ORDER BY e.extname
"#;

const ENUM_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS oid,
       n.nspname AS schema,
       t.typname AS name,
       pg_get_userbyid(t.typowner) AS owner,
       coalesce(array_to_string(t.typacl, ' '), '') AS acl,
       coalesce(obj_description(t.oid, 'pg_type'), '') AS comment,
       (SELECT string_agg(e.enumlabel, E'\n' ORDER BY e.enumsortorder)
        FROM pg_catalog.pg_enum e WHERE e.enumtypid = t.oid) AS labels
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE t.typtype = 'e'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
ORDER BY t.oid
"#;

const COMPOSITE_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS oid,
       n.nspname AS schema,
       t.typname AS name,
       pg_get_userbyid(t.typowner) AS owner,
       coalesce(array_to_string(t.typacl, ' '), '') AS acl,
       coalesce(obj_description(t.oid, 'pg_type'), '') AS comment
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
JOIN pg_catalog.pg_class c ON c.oid = t.typrelid
WHERE t.typtype = 'c'
  AND c.relkind = 'c'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
ORDER BY t.oid
"#;

const COMPOSITE_FIELDS_SQL: &str = r#"
SELECT n.nspname AS schema,
       t.typname AS name,
       a.attname AS field,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_type t ON t.typrelid = c.oid
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE c.relkind = 'c' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY n.nspname, t.typname, a.attnum
"#;

const DOMAIN_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS oid,
       n.nspname AS schema,
       t.typname AS name,
       pg_get_userbyid(t.typowner) AS owner,
       coalesce(array_to_string(t.typacl, ' '), '') AS acl,
       coalesce(obj_description(t.oid, 'pg_type'), '') AS comment,
       pg_catalog.format_type(t.typbasetype, t.typtypmod) AS base_type,
       t.typnotnull AS not_null,
       coalesce(t.typdefault, '') AS default_expr
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE t.typtype = 'd'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
ORDER BY t.oid
"#;

const DOMAIN_CONSTRAINTS_SQL: &str = r#"
SELECT n.nspname AS schema,
       t.typname AS name,
       con.conname AS constraint_name,
       pg_get_constraintdef(con.oid, true) AS definition,
       coalesce(obj_description(con.oid, 'pg_constraint'), '') AS comment
FROM pg_catalog.pg_constraint con
JOIN pg_catalog.pg_type t ON t.oid = con.contypid
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE con.contype = 'c'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
ORDER BY n.nspname, t.typname, con.conname
"#;

const SEQUENCES_SQL: &str = r#"
SELECT c.oid::bigint AS oid,
       n.nspname AS schema,
       c.relname AS name,
       pg_get_userbyid(c.relowner) AS owner,
       coalesce(array_to_string(c.relacl, ' '), '') AS acl,
       coalesce(obj_description(c.oid, 'pg_class'), '') AS comment,
       s.seqstart AS start,
       s.seqincrement AS increment,
       s.seqmin AS min,
       s.seqmax AS max,
       s.seqcache AS cache,
       s.seqcycle AS cycle,
       coalesce((SELECT pn.nspname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
                 LIMIT 1), '') AS owned_by_schema,
       coalesce((SELECT pc.relname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
                 LIMIT 1), '') AS owned_by_table,
       coalesce((SELECT pa.attname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_attribute pa ON pa.attrelid = d.refobjid AND pa.attnum = d.refobjsubid
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
                 LIMIT 1), '') AS owned_by_column,
       coalesce((SELECT ps.last_value::text FROM pg_catalog.pg_sequences ps
                 WHERE ps.schemaname = n.nspname AND ps.sequencename = c.relname), '') AS last_value
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_sequence s ON s.seqrelid = c.oid
WHERE c.relkind = 'S'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('i', 'e'))
ORDER BY n.nspname, c.relname
"#;

const RELATIONS_SQL: &str = r#"
SELECT c.oid::bigint AS oid,
       n.nspname AS schema,
       c.relname AS name,
       c.relkind::text AS relkind,
       pg_get_userbyid(c.relowner) AS owner,
       coalesce(array_to_string(c.relacl, ' '), '') AS acl,
       coalesce(obj_description(c.oid, 'pg_class'), '') AS comment,
       CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid, true) ELSE '' END AS definition,
       CASE WHEN c.relispartition THEN pg_get_expr(c.relpartbound, c.oid, true) ELSE '' END AS partition_bound,
       CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) ELSE '' END AS partition_key,
       coalesce((SELECT pn.nspname FROM pg_catalog.pg_inherits i
                 JOIN pg_catalog.pg_class pc ON pc.oid = i.inhparent
                 JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace
                 WHERE i.inhrelid = c.oid LIMIT 1), '') AS parent_schema,
       coalesce((SELECT pc.relname FROM pg_catalog.pg_inherits i
                 JOIN pg_catalog.pg_class pc ON pc.oid = i.inhparent
                 WHERE i.inhrelid = c.oid LIMIT 1), '') AS parent_table,
       coalesce((SELECT s.srvname FROM pg_catalog.pg_foreign_table ft
                 JOIN pg_catalog.pg_foreign_server s ON s.oid = ft.ftserver
                 WHERE ft.ftrelid = c.oid), '') AS foreign_server
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname, c.relname
"#;

const COLUMNS_SQL: &str = r#"
SELECT n.nspname AS schema,
       c.relname AS table_name,
       a.attname AS name,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
       a.attnotnull AS not_null,
       coalesce(pg_get_expr(d.adbin, d.adrelid, true), '') AS default_expr,
       a.attidentity::text AS identity,
       a.attgenerated::text AS generated,
       coalesce(col_description(a.attrelid, a.attnum), '') AS comment,
       coalesce(pg_get_serial_sequence(
           quote_ident(n.nspname) || '.' || quote_ident(c.relname), a.attname), '') AS serial_sequence
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
WHERE a.attnum > 0
  AND NOT a.attisdropped
  AND c.relkind IN ('r', 'p', 'f', 'm', 'v')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend dep
      WHERE dep.classid = 'pg_class'::regclass AND dep.objid = c.oid AND dep.deptype = 'e')
ORDER BY n.nspname, c.relname, a.attnum
"#;

const CONSTRAINTS_SQL: &str = r#"
SELECT n.nspname AS schema,
       c.relname AS table_name,
       con.conname AS name,
       con.contype::text AS kind,
       pg_get_constraintdef(con.oid, true) AS definition,
       coalesce(obj_description(con.oid, 'pg_constraint'), '') AS comment,
       coalesce(fn.nspname || '.' || fc.relname, '') AS referenced_table
FROM pg_catalog.pg_constraint con
JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_class fc ON fc.oid = con.confrelid
LEFT JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace
WHERE con.contype IN ('p', 'u', 'f', 'c', 'x')
  AND con.conparentid = 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_constraint'::regclass AND d.objid = con.oid AND d.deptype = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname, c.relname, con.conname
"#;

const INDEXES_SQL: &str = r#"
SELECT n.nspname AS schema,
       c.relname AS table_name,
       ic.relname AS name,
       pg_get_indexdef(i.indexrelid) AS definition,
       coalesce(obj_description(i.indexrelid, 'pg_class'), '') AS comment,
       pg_get_userbyid(ic.relowner) AS owner
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
JOIN pg_catalog.pg_class c ON c.oid = i.indrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE i.indisvalid
  AND c.relkind IN ('r', 'p', 'm')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_constraint con
      WHERE con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x'))
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_inherits inh WHERE inh.inhrelid = i.indexrelid)
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = i.indexrelid AND d.deptype = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname, c.relname, ic.relname
"#;

const FUNCTIONS_SQL: &str = r#"
SELECT p.oid::bigint AS oid,
       n.nspname AS schema,
       p.proname AS name,
       pg_get_function_identity_arguments(p.oid) AS arguments,
       pg_get_userbyid(p.proowner) AS owner,
       coalesce(array_to_string(p.proacl, ' '), '') AS acl,
       coalesce(obj_description(p.oid, 'pg_proc'), '') AS comment,
       pg_get_functiondef(p.oid) AS definition,
       p.prokind::text AS kind
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE p.prokind IN ('f', 'p')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
ORDER BY p.oid
"#;

const TRIGGERS_SQL: &str = r#"
SELECT n.nspname AS schema,
       c.relname AS table_name,
       t.tgname AS name,
       pg_get_triggerdef(t.oid, true) AS definition,
       coalesce(obj_description(t.oid, 'pg_trigger'), '') AS comment
FROM pg_catalog.pg_trigger t
JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE NOT t.tgisinternal
  AND t.tgparentid = 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_trigger'::regclass AND d.objid = t.oid AND d.deptype = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname, c.relname, t.tgname
"#;
