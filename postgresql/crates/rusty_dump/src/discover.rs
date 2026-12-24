//! Catalog discovery and table data reads over a client connection.
//!
//! [`Snapshot`] opens a `REPEATABLE READ` transaction and keeps it open while
//! the catalog and the table data are read, so every query sees the same
//! snapshot. The transaction is committed by [`Snapshot::finish`].

use std::collections::BTreeMap;

use rusty_client::{Client, QueryResult};

use crate::DumpError;
use crate::archive::{EntryKind, Section};
use crate::catalog::{
    Catalog, Column, CompositeField, Constraint, ConstraintKind, Database, Domain, Extension,
    ExtraObject, Function, FunctionKind, Identity, Index, LargeObject, OwnedBy, Relation,
    RelationKind, Schema, Sequence, SequenceParameters, SerialKind, ServerFlavor, Trigger, Type,
    TypeKind,
};
use crate::quote::{comment_statement, qualified_name, quote_ident, quote_literal};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Flavor {
    #[default]
    Postgres,
    Rusty,
}

/// Transaction statement used for a serializable, deferrable snapshot.
pub const SERIALIZABLE_DEFERRABLE_BEGIN: &str = "BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE";

/// The statement that adopts an exported snapshot.
pub fn snapshot_statement(snapshot: &str) -> String {
    format!(
        "SET TRANSACTION SNAPSHOT {}",
        crate::quote::quote_literal(snapshot)
    )
}

/// A connection holding a consistent snapshot open.
#[derive(Debug)]
pub struct Snapshot {
    client: Client,
    flavor: Flavor,
    database_hint: String,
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
    pub fn begin(client: Client) -> Result<Self, DumpError> {
        Self::begin_with(client, "BEGIN ISOLATION LEVEL REPEATABLE READ")
    }

    /// Opens a serializable, deferrable snapshot transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction statement.
    pub fn begin_serializable(client: Client) -> Result<Self, DumpError> {
        Self::begin_with(client, SERIALIZABLE_DEFERRABLE_BEGIN)
    }

    fn begin_with(mut client: Client, statement: &str) -> Result<Self, DumpError> {
        client.simple_query(statement)?;
        // An empty search path makes the server's deparse functions emit
        // schema-qualified names, which is what a restore with an empty
        // search path needs.
        client.simple_query("SET search_path = ''")?;
        Ok(Self {
            client,
            flavor: Flavor::Postgres,
            database_hint: String::new(),
        })
    }

    /// Opens the snapshot transaction and records the database name.
    ///
    /// Servers whose `pg_database` catalog is not exposed as rows still get a
    /// correct database identity in the dump.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction statement.
    pub fn begin_in(client: Client, database: impl Into<String>) -> Result<Self, DumpError> {
        let mut snapshot = Self::begin(client)?;
        snapshot.database_hint = database.into();
        Ok(snapshot)
    }

    /// Opens a serializable, deferrable snapshot and records the database
    /// name.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction statement.
    pub fn begin_in_serializable(
        client: Client,
        database: impl Into<String>,
    ) -> Result<Self, DumpError> {
        let mut snapshot = Self::begin_serializable(client)?;
        snapshot.database_hint = database.into();
        Ok(snapshot)
    }

    /// Begins a snapshot that reuses an exported snapshot identifier and
    /// records the database name.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction or the snapshot.
    pub fn begin_in_with_snapshot(
        client: Client,
        database: impl Into<String>,
        snapshot: &str,
    ) -> Result<Self, DumpError> {
        let mut session = Self::begin_with_snapshot(client, snapshot)?;
        session.database_hint = database.into();
        Ok(session)
    }

    /// Begins a snapshot that reuses an exported snapshot identifier.
    ///
    /// The transaction that exported the snapshot must stay open until this
    /// connection has finished.
    ///
    /// # Errors
    ///
    /// Returns an error if the server rejects the transaction or the snapshot.
    pub fn begin_with_snapshot(mut client: Client, snapshot: &str) -> Result<Self, DumpError> {
        client.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        client.simple_query(&snapshot_statement(snapshot))?;
        client.simple_query("SET search_path = ''")?;
        Ok(Self {
            client,
            flavor: Flavor::Postgres,
            database_hint: String::new(),
        })
    }

    /// Whether the server provides `pg_export_snapshot`.
    ///
    /// Parallel dumps need it to give workers the leader's snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog query fails.
    pub fn supports_snapshot_export(&mut self) -> Result<bool, DumpError> {
        let result = query_result(
            &mut self.client,
            "SELECT count(*) AS n FROM pg_catalog.pg_proc \
             WHERE proname::text = 'pg_export_snapshot'",
        )?;
        let value = result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_deref())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        Ok(value.parse::<i64>().unwrap_or(0) > 0)
    }

    /// Exports the current snapshot for other connections.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or returns no identifier.
    pub fn export_snapshot(&mut self) -> Result<String, DumpError> {
        let result = query_result(&mut self.client, "SELECT pg_export_snapshot()")?;
        let value = result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_deref())
            .unwrap_or_default();
        let text = std::str::from_utf8(value)
            .map_err(|_| DumpError::Catalog("snapshot id is not UTF-8".to_owned()))?;
        if text.is_empty() {
            return Err(DumpError::Catalog(
                "pg_export_snapshot returned no identifier".to_owned(),
            ));
        }
        Ok(text.to_owned())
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
        self.flavor = self.detect_flavor()?;
        let mut catalog = Catalog {
            flavor: match self.flavor {
                Flavor::Rusty => ServerFlavor::Rusty,
                Flavor::Postgres => ServerFlavor::Postgres,
            },
            database: self.database()?,
            schemas: self.schemas()?,
            extensions: self.extensions()?,
            types: self.types()?,
            sequences: self.sequences()?,
            relations: self.relations()?,
            functions: self.functions()?,
            triggers: self.triggers()?,
            extras: self.extras()?,
            large_objects: self.large_objects()?,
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

    fn detect_flavor(&mut self) -> Result<Flavor, DumpError> {
        let result = query_result(&mut self.client, "SELECT version()")?;
        let text = result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_deref())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        Ok(if text.contains("Rusty PostgreSQL") {
            Flavor::Rusty
        } else {
            Flavor::Postgres
        })
    }

    fn database(&mut self) -> Result<Database, DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            DATABASE_RUSTY_SQL
        } else {
            DATABASE_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        if rows.rows.is_empty() && self.flavor == Flavor::Rusty {
            return Ok(Database {
                name: if self.database_hint.is_empty() {
                    "postgres".to_owned()
                } else {
                    self.database_hint.clone()
                },
                encoding: "UTF8".to_owned(),
                ..Database::default()
            });
        }
        let row = rows.first()?;
        Ok(Database {
            name: rows.text(row, "name")?.to_owned(),
            encoding: encoding_name(rows.i64(row, "encoding_code")?),
            owner: rows.text(row, "owner")?.to_owned(),
            acl: split_acl(rows.text(row, "acl")?),
            comment: none_if_empty(rows.text(row, "comment")?),
            collate: rows.text(row, "collate")?.to_owned(),
            ctype: rows.text(row, "ctype")?.to_owned(),
        })
    }

    fn schemas(&mut self) -> Result<Vec<Schema>, DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            SCHEMAS_RUSTY_SQL
        } else {
            SCHEMAS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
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
        let sql = if self.flavor == Flavor::Rusty {
            EXTENSIONS_RUSTY_SQL
        } else {
            EXTENSIONS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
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

    fn rusty_types(&mut self) -> Result<Vec<Type>, DumpError> {
        let rows = Rows::fetch(&mut self.client, ENUM_TYPES_RUSTY_SQL)?;
        let mut types: Vec<Type> = Vec::new();
        for row in &rows.rows {
            let oid = rows.oid(row, "oid")?;
            let label = rows.text(row, "label")?.to_owned();
            if let Some(last) = types.last_mut() {
                if last.oid == oid {
                    if let TypeKind::Enum(labels) = &mut last.kind {
                        labels.push(label);
                    }
                    continue;
                }
            }
            let schema = schema_name(
                rows.text(row, "namespace_oid")?.parse().unwrap_or(0),
                rows.text(row, "schema")?,
            );
            types.push(Type {
                oid,
                schema,
                name: rows.text(row, "name")?.to_owned(),
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: None,
                kind: TypeKind::Enum(vec![label]),
            });
        }
        Ok(types)
    }

    fn types(&mut self) -> Result<Vec<Type>, DumpError> {
        if self.flavor == Flavor::Rusty {
            return self.rusty_types();
        }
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
        let sql = if self.flavor == Flavor::Rusty {
            SEQUENCES_RUSTY_SQL
        } else {
            SEQUENCES_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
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
                parameters_known: self.flavor != Flavor::Rusty,
                last_value,
                is_called: last_value.is_some(),
                owned_by,
                identity: rows.boolean(row, "identity")?,
            });
        }
        Ok(sequences)
    }

    fn relations(&mut self) -> Result<Vec<Relation>, DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            RELATIONS_RUSTY_SQL
        } else {
            RELATIONS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        let mut relations = Vec::new();
        for row in &rows.rows {
            let schema = if self.flavor == Flavor::Rusty {
                schema_name(rows.oid(row, "namespace_oid")?, rows.text(row, "schema")?)
            } else {
                rows.text(row, "schema")?.to_owned()
            };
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
                schema,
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
                extension_config: rows.boolean(row, "extension_config")?,
                row_security: rows.boolean(row, "row_security")?,
                force_row_security: rows.boolean(row, "force_row_security")?,
            });
        }
        Ok(relations)
    }

    fn functions(&mut self) -> Result<Vec<Function>, DumpError> {
        if self.flavor == Flavor::Rusty {
            return self.rusty_functions();
        }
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

    fn rusty_functions(&mut self) -> Result<Vec<Function>, DumpError> {
        let type_rows = Rows::fetch(&mut self.client, TYPE_NAMES_RUSTY_SQL)?;
        let mut type_names = BTreeMap::new();
        for row in &type_rows.rows {
            let oid: u32 = type_rows
                .text(row, "oid")?
                .parse()
                .map_err(|_| DumpError::Catalog("bad type OID".to_owned()))?;
            type_names.insert(
                oid,
                format_type_rusty(
                    type_rows.text(row, "schema")?,
                    type_rows.text(row, "name")?,
                    type_rows.text(row, "category")?,
                    type_rows.text(row, "element_type")?,
                    -1,
                ),
            );
        }
        let rows = Rows::fetch(&mut self.client, FUNCTIONS_RUSTY_SQL)?;
        let mut functions = Vec::new();
        for row in &rows.rows {
            let arguments = rows
                .text(row, "argtypes")?
                .split_whitespace()
                .filter_map(|oid| oid.parse::<u32>().ok())
                .map(|oid| {
                    type_names
                        .get(&oid)
                        .cloned()
                        .unwrap_or_else(|| format!("oid_{oid}"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let return_type = rows
                .text(row, "rettype")?
                .parse::<u32>()
                .ok()
                .and_then(|oid| type_names.get(&oid).cloned())
                .unwrap_or_else(|| "void".to_owned());
            let kind = match rows.text(row, "kind")? {
                "p" => FunctionKind::Procedure,
                _ => FunctionKind::Function,
            };
            let schema = rows.text(row, "schema")?;
            let name = rows.text(row, "name")?;
            let keyword = match kind {
                FunctionKind::Procedure => "PROCEDURE",
                FunctionKind::Function => "FUNCTION",
            };
            let mut sql = format!(
                "CREATE OR REPLACE {keyword} {}({arguments})",
                qualified_name(schema, name)
            );
            if kind == FunctionKind::Function {
                sql.push_str(&format!(" RETURNS {return_type}"));
            }
            sql.push_str(&format!(
                " LANGUAGE sql AS {};\n",
                quote_literal(rows.text(row, "source")?)
            ));
            functions.push(Function {
                oid: rows.oid(row, "oid")?,
                schema: schema.to_owned(),
                name: name.to_owned(),
                arguments,
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: None,
                definition: sql,
                kind,
            });
        }
        Ok(functions)
    }

    fn triggers(&mut self) -> Result<Vec<Trigger>, DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            TRIGGERS_RUSTY_SQL
        } else {
            TRIGGERS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        let mut triggers = Vec::new();
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let table = rows.text(row, "table_name")?;
            let name = rows.text(row, "name")?;
            let definition = if self.flavor == Flavor::Rusty {
                rusty_trigger_definition(
                    schema,
                    table,
                    name,
                    rows.i64(row, "tgtype")?,
                    rows.text(row, "function_schema")?,
                    rows.text(row, "function_name")?,
                )
            } else {
                rows.text(row, "definition")?.to_owned()
            };
            triggers.push(Trigger {
                schema: schema.to_owned(),
                table: table.to_owned(),
                name: name.to_owned(),
                definition,
                comment: none_if_empty(rows.text(row, "comment")?),
            });
        }
        Ok(triggers)
    }

    fn large_objects(&mut self) -> Result<Vec<LargeObject>, DumpError> {
        if self.flavor == Flavor::Rusty {
            return Ok(Vec::new());
        }
        let rows = Rows::fetch(&mut self.client, LARGE_OBJECTS_SQL)?;
        let mut objects = Vec::new();
        for row in &rows.rows {
            let oid = rows.oid(row, "oid")?;
            let data = self.read_large_object_data(oid)?;
            objects.push(LargeObject {
                oid,
                owner: rows.text(row, "owner")?.to_owned(),
                acl: split_acl(rows.text(row, "acl")?),
                comment: none_if_empty(rows.text(row, "comment")?),
                data,
            });
        }
        Ok(objects)
    }

    fn read_large_object_data(&mut self, oid: u32) -> Result<Vec<u8>, DumpError> {
        let rows = Rows::fetch(
            &mut self.client,
            &format!("SELECT encode(lo_get({oid}), 'hex') AS \"data\""),
        )?;
        let row = rows.first()?;
        let hex = rows.text(row, "data")?;
        decode_hex(hex)
    }

    fn extras(&mut self) -> Result<Vec<ExtraObject>, DumpError> {
        if self.flavor == Flavor::Rusty {
            return Ok(Vec::new());
        }
        let mut extras = Vec::new();

        let rows = Rows::fetch(&mut self.client, RULES_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let table = rows.text(row, "table_name")?;
            let qualified = qualified_name(schema, table);
            let name = quote_ident(rows.text(row, "name")?);
            let definition = rows.text(row, "definition")?.trim().trim_end_matches(';');
            let sql = format!("{definition};\n");
            let display = format!("{name} ON {qualified}");
            extras.push(ExtraObject {
                kind: EntryKind::Rule,
                section: Section::PostData,
                name: display.clone(),
                table: Some(qualified.clone()),
                sql,
                drop: Some(format!("DROP RULE {name} ON {qualified};\n")),
                drop_if_exists: Some(format!("DROP RULE IF EXISTS {name} ON {qualified};\n")),
            });
            let enabled = rows.text(row, "enabled")?;
            let state = match enabled {
                "D" => "DISABLE RULE",
                "R" => "ENABLE REPLICA RULE",
                "A" => "ENABLE ALWAYS RULE",
                _ => "",
            };
            if !state.is_empty() {
                extras.push(ExtraObject {
                    kind: EntryKind::Other,
                    section: Section::PostData,
                    name: format!("RULE STATE {display}"),
                    table: Some(qualified.clone()),
                    sql: format!("ALTER TABLE {qualified} {state} {name};\n"),
                    drop: None,
                    drop_if_exists: None,
                });
            }
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("RULE {display}"),
                &format!("RULE {name} ON {qualified}"),
                rows.text(row, "comment")?,
                Some(qualified),
            );
        }

        let rows = Rows::fetch(&mut self.client, POLICIES_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let table = rows.text(row, "table_name")?;
            let qualified = qualified_name(schema, table);
            let name = quote_ident(rows.text(row, "name")?);
            let permissive = if rows.boolean(row, "permissive")? {
                "PERMISSIVE"
            } else {
                "RESTRICTIVE"
            };
            let command = match rows.text(row, "command")? {
                "r" => "SELECT",
                "a" => "INSERT",
                "w" => "UPDATE",
                "d" => "DELETE",
                _ => "ALL",
            };
            let mut sql = format!(
                "CREATE POLICY {name} ON {qualified} AS {permissive} FOR {command} TO {}",
                rows.text(row, "roles")?
            );
            let using_expr = rows.text(row, "using_expr")?;
            if !using_expr.is_empty() {
                sql.push_str(&format!(" USING ({using_expr})"));
            }
            let check_expr = rows.text(row, "check_expr")?;
            if !check_expr.is_empty() {
                sql.push_str(&format!(" WITH CHECK ({check_expr})"));
            }
            sql.push_str(";\n");
            let display = format!("{name} ON {qualified}");
            extras.push(ExtraObject {
                kind: EntryKind::Policy,
                section: Section::PostData,
                name: display.clone(),
                table: Some(qualified.clone()),
                sql,
                drop: Some(format!("DROP POLICY {name} ON {qualified};\n")),
                drop_if_exists: Some(format!("DROP POLICY IF EXISTS {name} ON {qualified};\n")),
            });
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("POLICY {display}"),
                &format!("POLICY {name} ON {qualified}"),
                rows.text(row, "comment")?,
                Some(qualified),
            );
        }

        let rows = Rows::fetch(&mut self.client, PUBLICATIONS_SQL)?;
        for row in &rows.rows {
            let name = quote_ident(rows.text(row, "name")?);
            let mut publish = Vec::new();
            if rows.boolean(row, "do_insert")? {
                publish.push("insert");
            }
            if rows.boolean(row, "do_update")? {
                publish.push("update");
            }
            if rows.boolean(row, "do_delete")? {
                publish.push("delete");
            }
            if rows.boolean(row, "do_truncate")? {
                publish.push("truncate");
            }
            let mut sql = format!("CREATE PUBLICATION {name}");
            if rows.boolean(row, "all_tables")? {
                sql.push_str(" FOR ALL TABLES");
            } else {
                let tables = rows.text(row, "tables")?;
                if !tables.is_empty() {
                    sql.push_str(&format!(" FOR TABLE {tables}"));
                }
            }
            sql.push_str(&format!(
                " WITH (publish = {});\n",
                quote_literal(&publish.join(", "))
            ));
            extras.push(ExtraObject {
                kind: EntryKind::Publication,
                section: Section::PostData,
                name: name.clone(),
                table: None,
                sql,
                drop: Some(format!("DROP PUBLICATION {name};\n")),
                drop_if_exists: Some(format!("DROP PUBLICATION IF EXISTS {name};\n")),
            });
            push_owner(
                &mut extras,
                "PUBLICATION",
                &name,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PostData,
                None,
            );
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("PUBLICATION {name}"),
                &format!("PUBLICATION {name}"),
                rows.text(row, "comment")?,
                None,
            );
        }

        let rows = Rows::fetch(&mut self.client, SUBSCRIPTIONS_SQL)?;
        for row in &rows.rows {
            let name = quote_ident(rows.text(row, "name")?);
            let mut sql = format!(
                "CREATE SUBSCRIPTION {name} CONNECTION {} PUBLICATION {}",
                quote_literal(rows.text(row, "conninfo")?),
                rows.text(row, "publications")?
            );
            let slot = rows.text(row, "slot")?;
            let slot = if slot.is_empty() {
                "NONE".to_owned()
            } else {
                quote_literal(slot)
            };
            sql.push_str(&format!(
                " WITH (enabled = {}, slot_name = {slot});\n",
                rows.boolean(row, "enabled")?
            ));
            extras.push(ExtraObject {
                kind: EntryKind::Subscription,
                section: Section::PostData,
                name: name.clone(),
                table: None,
                sql,
                drop: Some(format!("DROP SUBSCRIPTION {name};\n")),
                drop_if_exists: Some(format!("DROP SUBSCRIPTION IF EXISTS {name};\n")),
            });
            push_owner(
                &mut extras,
                "SUBSCRIPTION",
                &name,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PostData,
                None,
            );
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("SUBSCRIPTION {name}"),
                &format!("SUBSCRIPTION {name}"),
                rows.text(row, "comment")?,
                None,
            );
        }

        let rows = Rows::fetch(&mut self.client, COLLATIONS_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let qualified = qualified_name(schema, rows.text(row, "name")?);
            let provider = match rows.text(row, "provider")? {
                "i" => "icu",
                "b" => "builtin",
                "d" => "default",
                _ => "libc",
            };
            let mut sql = format!("CREATE COLLATION {qualified} (provider = {provider}");
            let collate = rows.text(row, "collate")?;
            let ctype = rows.text(row, "ctype")?;
            let locale = rows.text(row, "locale")?;
            let rules = rows.text(row, "rules")?;
            if !collate.is_empty() {
                sql.push_str(&format!(", lc_collate = {}", quote_literal(collate)));
            }
            if !ctype.is_empty() {
                sql.push_str(&format!(", lc_ctype = {}", quote_literal(ctype)));
            }
            if !locale.is_empty() {
                sql.push_str(&format!(", locale = {}", quote_literal(locale)));
            }
            if !rules.is_empty() {
                sql.push_str(&format!(", rules = {}", quote_literal(rules)));
            }
            sql.push_str(");\n");
            extras.push(ExtraObject {
                kind: EntryKind::Collation,
                section: Section::PreData,
                name: qualified.clone(),
                table: None,
                sql,
                drop: Some(format!("DROP COLLATION {qualified};\n")),
                drop_if_exists: Some(format!("DROP COLLATION IF EXISTS {qualified};\n")),
            });
            push_owner(
                &mut extras,
                "COLLATION",
                &qualified,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PreData,
                None,
            );
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PreData,
                &format!("COLLATION {qualified}"),
                &format!("COLLATION {qualified}"),
                rows.text(row, "comment")?,
                None,
            );
        }

        let rows = Rows::fetch(&mut self.client, STATISTICS_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let qualified = qualified_name(schema, rows.text(row, "name")?);
            let definition = rows.text(row, "definition")?;
            if definition.is_empty() {
                continue;
            }
            let table = rows.text(row, "table_name")?;
            let table = if table.is_empty() {
                None
            } else {
                Some(qualified_name(schema, table))
            };
            extras.push(ExtraObject {
                kind: EntryKind::Statistics,
                section: Section::PostData,
                name: qualified.clone(),
                table: table.clone(),
                sql: format!("{};\n", definition.trim().trim_end_matches(';')),
                drop: Some(format!("DROP STATISTICS {qualified};\n")),
                drop_if_exists: Some(format!("DROP STATISTICS IF EXISTS {qualified};\n")),
            });
            push_owner(
                &mut extras,
                "STATISTICS",
                &qualified,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PostData,
                table.clone(),
            );
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("STATISTICS {qualified}"),
                &format!("STATISTICS {qualified}"),
                rows.text(row, "comment")?,
                table,
            );
        }

        let rows = Rows::fetch(&mut self.client, STORAGE_SQL)?;
        for row in &rows.rows {
            let schema = rows.text(row, "schema")?;
            let name = quote_ident(rows.text(row, "name")?);
            let qualified = format!("{}.{name}", quote_ident(schema));
            let options = rows.text(row, "options")?;
            if options.is_empty() {
                continue;
            }
            let table_schema = rows.text(row, "table_schema")?;
            let table_name = rows.text(row, "table_name")?;
            let table = if table_name.is_empty() {
                None
            } else {
                Some(qualified_name(table_schema, table_name))
            };
            let (object_type, display) = match rows.text(row, "relkind")? {
                "i" => ("INDEX", format!("INDEX {qualified}")),
                "S" => ("SEQUENCE", format!("SEQUENCE {qualified}")),
                "m" => (
                    "MATERIALIZED VIEW",
                    format!("MATERIALIZED VIEW {qualified}"),
                ),
                "v" => ("VIEW", format!("VIEW {qualified}")),
                "f" => ("FOREIGN TABLE", format!("FOREIGN TABLE {qualified}")),
                _ => ("TABLE", format!("TABLE {qualified}")),
            };
            extras.push(ExtraObject {
                kind: EntryKind::StorageParameter,
                section: Section::PostData,
                name: display.clone(),
                table,
                sql: format!("ALTER {object_type} {qualified} SET ({options});\n"),
                drop: None,
                drop_if_exists: None,
            });
        }

        let rows = Rows::fetch(&mut self.client, SECURITY_LABELS_SQL)?;
        for row in &rows.rows {
            let target = rows.text(row, "target")?;
            let table = rows.text(row, "table_name")?;
            extras.push(ExtraObject {
                kind: EntryKind::SecurityLabel,
                section: Section::PostData,
                name: target.to_owned(),
                table: if table.is_empty() {
                    None
                } else {
                    Some(table.to_owned())
                },
                sql: format!(
                    "SECURITY LABEL FOR {} ON {target} IS {};\n",
                    quote_ident(rows.text(row, "provider")?),
                    quote_literal(rows.text(row, "label")?)
                ),
                drop: None,
                drop_if_exists: None,
            });
        }

        let rows = Rows::fetch(&mut self.client, EVENT_TRIGGERS_SQL)?;
        for row in &rows.rows {
            let name = quote_ident(rows.text(row, "name")?);
            let tags = rows.text(row, "tags")?;
            let mut sql = format!(
                "CREATE EVENT TRIGGER {name} ON {}",
                quote_ident(rows.text(row, "event")?)
            );
            if !tags.is_empty() {
                sql.push_str(&format!(" WHEN TAG IN ({tags})"));
            }
            sql.push_str(&format!(
                " EXECUTE FUNCTION {};\n",
                rows.text(row, "function")?
            ));
            extras.push(ExtraObject {
                kind: EntryKind::EventTrigger,
                section: Section::PostData,
                name: name.clone(),
                table: None,
                sql,
                drop: Some(format!("DROP EVENT TRIGGER {name};\n")),
                drop_if_exists: Some(format!("DROP EVENT TRIGGER IF EXISTS {name};\n")),
            });
            push_owner(
                &mut extras,
                "EVENT TRIGGER",
                &name,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PostData,
                None,
            );
            let enable = match rows.text(row, "enabled")? {
                "D" => "DISABLE",
                "R" => "ENABLE REPLICA",
                "A" => "ENABLE ALWAYS",
                _ => "ENABLE",
            };
            extras.push(ExtraObject {
                kind: EntryKind::Other,
                section: Section::PostData,
                name: format!("STATE {name}"),
                table: None,
                sql: format!("ALTER EVENT TRIGGER {name} {enable};\n"),
                drop: None,
                drop_if_exists: None,
            });
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PostData,
                &format!("EVENT TRIGGER {name}"),
                &format!("EVENT TRIGGER {name}"),
                rows.text(row, "comment")?,
                None,
            );
        }

        let rows = Rows::fetch(&mut self.client, FOREIGN_SERVERS_SQL)?;
        for row in &rows.rows {
            let name = quote_ident(rows.text(row, "name")?);
            let mut sql = format!("CREATE SERVER {name}");
            let server_type = rows.text(row, "server_type")?;
            if !server_type.is_empty() {
                sql.push_str(&format!(" TYPE {}", quote_literal(server_type)));
            }
            let version = rows.text(row, "version")?;
            if !version.is_empty() {
                sql.push_str(&format!(" VERSION {}", quote_literal(version)));
            }
            sql.push_str(&format!(
                " FOREIGN DATA WRAPPER {}",
                quote_ident(rows.text(row, "fdw")?)
            ));
            let options = rows.text(row, "options")?;
            if !options.is_empty() {
                sql.push_str(&format!(" OPTIONS ({options})"));
            }
            sql.push_str(";\n");
            extras.push(ExtraObject {
                kind: EntryKind::ForeignServer,
                section: Section::PreData,
                name: name.clone(),
                table: None,
                sql,
                drop: Some(format!("DROP SERVER {name};\n")),
                drop_if_exists: Some(format!("DROP SERVER IF EXISTS {name};\n")),
            });
            push_owner(
                &mut extras,
                "SERVER",
                &name,
                rows.text(row, "owner")?,
                EntryKind::Owner,
                Section::PreData,
                None,
            );
            push_comment(
                &mut extras,
                EntryKind::Comment,
                Section::PreData,
                &format!("SERVER {name}"),
                &format!("SERVER {name}"),
                rows.text(row, "comment")?,
                None,
            );
        }

        let rows = Rows::fetch(&mut self.client, USER_MAPPINGS_SQL)?;
        for row in &rows.rows {
            let server = quote_ident(rows.text(row, "server")?);
            let user = rows.text(row, "username")?;
            let grantee = if user.is_empty() {
                "PUBLIC".to_owned()
            } else {
                quote_ident(user)
            };
            let options = rows.text(row, "options")?;
            let mut sql = format!("CREATE USER MAPPING FOR {grantee} SERVER {server}");
            if !options.is_empty() {
                sql.push_str(&format!(" OPTIONS ({options})"));
            }
            sql.push_str(";\n");
            extras.push(ExtraObject {
                kind: EntryKind::UserMapping,
                section: Section::PreData,
                name: format!("{grantee} ON {server}"),
                table: None,
                sql,
                drop: Some(format!(
                    "DROP USER MAPPING FOR {grantee} SERVER {server};\n"
                )),
                drop_if_exists: Some(format!(
                    "DROP USER MAPPING IF EXISTS FOR {grantee} SERVER {server};\n"
                )),
            });
        }

        Ok(extras)
    }

    fn attach_columns(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            COLUMNS_RUSTY_SQL
        } else {
            COLUMNS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let schema = if self.flavor == Flavor::Rusty {
                schema_name(rows.oid(row, "namespace_oid")?, rows.text(row, "schema")?)
            } else {
                rows.text(row, "schema")?.to_owned()
            };
            let key = (schema, rows.text(row, "table_name")?.to_owned());
            let Some(&index) = positions.get(&key) else {
                continue;
            };
            let mut type_name = rows.text(row, "type_name")?.to_owned();
            if type_name.is_empty() {
                let type_schema = schema_name(
                    rows.oid(row, "type_namespace_oid")?,
                    rows.text(row, "type_schema")?,
                );
                type_name = format_type_rusty(
                    &type_schema,
                    rows.text(row, "base_type")?,
                    rows.text(row, "type_category")?,
                    rows.text(row, "element_type")?,
                    i32::try_from(rows.i64(row, "type_mod")?).unwrap_or(-1),
                );
            }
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
                acl: split_acl(rows.text(row, "acl")?),
                serial,
            });
        }
        Ok(())
    }

    fn attach_constraints(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            CONSTRAINTS_RUSTY_SQL
        } else {
            CONSTRAINTS_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let schema = if self.flavor == Flavor::Rusty {
                schema_name(rows.oid(row, "namespace_oid")?, rows.text(row, "schema")?)
            } else {
                rows.text(row, "schema")?.to_owned()
            };
            let key = (schema, rows.text(row, "table_name")?.to_owned());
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
            let (definition, referenced) = if self.flavor == Flavor::Rusty {
                let referenced_schema = schema_name(
                    rows.text(row, "referenced_namespace_oid")?
                        .parse()
                        .unwrap_or(0),
                    rows.text(row, "referenced_schema")?,
                );
                let referenced_table = rows.text(row, "referenced_table")?;
                let referenced = if referenced_schema.is_empty() || referenced_table.is_empty() {
                    String::new()
                } else {
                    qualified_name(&referenced_schema, referenced_table)
                };
                let Some(definition) = rusty_constraint_definition(
                    &catalog.relations[index],
                    kind,
                    rows.text(row, "conkey")?,
                    rows.text(row, "consrc")?,
                    &referenced,
                ) else {
                    continue;
                };
                (definition, referenced)
            } else {
                (
                    rows.text(row, "definition")?.to_owned(),
                    rows.text(row, "referenced_table")?.to_owned(),
                )
            };
            catalog.relations[index].constraints.push(Constraint {
                name: rows.text(row, "name")?.to_owned(),
                kind,
                definition,
                comment: none_if_empty(rows.text(row, "comment")?),
                referenced_table: none_if_empty(&referenced),
            });
        }
        Ok(())
    }

    fn attach_indexes(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        let sql = if self.flavor == Flavor::Rusty {
            INDEXES_RUSTY_SQL
        } else {
            INDEXES_SQL
        };
        let rows = Rows::fetch(&mut self.client, sql)?;
        let positions: BTreeMap<(String, String), usize> = catalog
            .relations
            .iter()
            .enumerate()
            .map(|(index, relation)| ((relation.schema.clone(), relation.name.clone()), index))
            .collect();
        for row in &rows.rows {
            let schema = if self.flavor == Flavor::Rusty {
                schema_name(rows.oid(row, "namespace_oid")?, rows.text(row, "schema")?)
            } else {
                rows.text(row, "schema")?.to_owned()
            };
            let key = (schema, rows.text(row, "table_name")?.to_owned());
            let Some(&index) = positions.get(&key) else {
                continue;
            };
            let name = rows.text(row, "name")?.to_owned();
            let (definition, comment) = if self.flavor == Flavor::Rusty {
                (
                    rusty_index_definition(
                        &catalog.relations[index],
                        &name,
                        rows.text(row, "access_method")?,
                        rows.boolean(row, "is_unique")?,
                        rows.text(row, "indkey")?,
                        rows.text(row, "indexprs")?,
                        rows.text(row, "indpred")?,
                    ),
                    None,
                )
            } else {
                (
                    rows.text(row, "definition")?.to_owned(),
                    none_if_empty(rows.text(row, "comment")?),
                )
            };
            catalog.relations[index].indexes.push(Index {
                name,
                definition,
                comment,
                owner: rows.text(row, "owner")?.to_owned(),
            });
        }
        Ok(())
    }

    fn read_sequence_values(&mut self, catalog: &mut Catalog) -> Result<(), DumpError> {
        if self.flavor == Flavor::Rusty || catalog.sequences.is_empty() {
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

/// Builds a constraint definition from the columns our server stores.
fn rusty_constraint_definition(
    relation: &Relation,
    kind: ConstraintKind,
    conkey: &str,
    consrc: &str,
    referenced: &str,
) -> Option<String> {
    let columns = constraint_column_list(relation, conkey);
    match kind {
        ConstraintKind::PrimaryKey if !columns.is_empty() => {
            Some(format!("PRIMARY KEY ({columns})"))
        }
        ConstraintKind::Unique if !columns.is_empty() => Some(format!("UNIQUE ({columns})")),
        ConstraintKind::ForeignKey if !columns.is_empty() && !referenced.is_empty() => {
            Some(format!("FOREIGN KEY ({columns}) REFERENCES {referenced}"))
        }
        ConstraintKind::Check => {
            let expression = consrc.trim();
            if expression.is_empty() {
                None
            } else {
                Some(format!("CHECK ({expression})"))
            }
        }
        _ => None,
    }
}

fn constraint_column_list(relation: &Relation, conkey: &str) -> String {
    conkey
        .split_whitespace()
        .filter_map(|item| item.parse::<usize>().ok())
        .filter_map(|number| relation.columns.get(number.saturating_sub(1)))
        .map(|column| quote_ident(&column.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Builds a `CREATE TRIGGER` statement from our server's `pg_trigger` row.
fn rusty_trigger_definition(
    schema: &str,
    table: &str,
    name: &str,
    tgtype: i64,
    function_schema: &str,
    function_name: &str,
) -> String {
    let mut events = Vec::new();
    if tgtype & 4 != 0 {
        events.push("INSERT");
    }
    if tgtype & 16 != 0 {
        events.push("UPDATE");
    }
    if tgtype & 8 != 0 {
        events.push("DELETE");
    }
    if tgtype & 32 != 0 {
        events.push("TRUNCATE");
    }
    let timing = if tgtype & 2 != 0 {
        "BEFORE"
    } else if tgtype & 64 != 0 {
        "INSTEAD OF"
    } else {
        "AFTER"
    };
    let level = if tgtype & 1 != 0 {
        "FOR EACH ROW"
    } else {
        "FOR EACH STATEMENT"
    };
    format!(
        "CREATE TRIGGER {} {timing} {} ON {} {level} EXECUTE FUNCTION {}()",
        quote_ident(name),
        events.join(" OR "),
        qualified_name(schema, table),
        qualified_name(function_schema, function_name)
    )
}

/// Builds a `CREATE INDEX` statement from the columns our server stores.
fn rusty_index_definition(
    relation: &Relation,
    name: &str,
    access_method: &str,
    unique: bool,
    indkey: &str,
    indexprs: &str,
    indpred: &str,
) -> String {
    let mut expressions = indexprs.split('\u{1f}').filter(|item| !item.is_empty());
    let mut items = Vec::new();
    for item in indkey.split_whitespace() {
        let number: i32 = item.parse().unwrap_or(-1);
        if number == 0 {
            if let Some(expression) = expressions.next() {
                items.push(expression.to_owned());
            }
        } else if let Some(column) = relation
            .columns
            .get(usize::try_from(number).unwrap_or(0).saturating_sub(1))
        {
            items.push(quote_ident(&column.name));
        }
    }
    let mut sql = format!(
        "CREATE {}INDEX {} ON {} USING {} ({})",
        if unique { "UNIQUE " } else { "" },
        quote_ident(name),
        relation.qualified_name(),
        access_method,
        items.join(", ")
    );
    if !indpred.is_empty() {
        sql.push_str(&format!(" WHERE {indpred}"));
    }
    sql
}

/// Formats a type from the pieces our server exposes, like `format_type`.
fn format_type_rusty(
    schema: &str,
    name: &str,
    category: &str,
    element: &str,
    typmod: i32,
) -> String {
    if category == "A" && !element.is_empty() {
        format!("{}[]", format_named_type(schema, element, typmod))
    } else {
        format_named_type(schema, name, typmod)
    }
}

fn format_named_type(schema: &str, name: &str, typmod: i32) -> String {
    let mut out = if schema.is_empty() || schema == "pg_catalog" {
        name.to_owned()
    } else {
        format!("{}.{}", quote_ident(schema), quote_ident(name))
    };
    if typmod < 0 {
        return out;
    }
    match name {
        "varchar" | "bpchar" | "character varying" | "character" => {
            out.push_str(&format!("({})", typmod - 4));
        }
        "numeric" | "decimal" => {
            let adjusted = typmod - 4;
            let precision = (adjusted >> 16) & 0xffff;
            let scale = adjusted & 0xffff;
            if scale > 0 {
                out.push_str(&format!("({precision},{scale})"));
            } else {
                out.push_str(&format!("({precision})"));
            }
        }
        "bit" | "varbit" | "timestamp" | "timestamptz" | "time" | "timetz" | "interval" => {
            out.push_str(&format!("({typmod})"));
        }
        _ => {}
    }
    out
}

/// Maps a PostgreSQL encoding number to its canonical name.
///
/// The numbers are stable PostgreSQL catalog values, so this works without
/// `pg_encoding_to_char`.
fn encoding_name(code: i64) -> String {
    let name = match code {
        0 => "SQL_ASCII",
        1 => "EUC_JP",
        2 => "EUC_CN",
        3 => "EUC_KR",
        4 => "EUC_TW",
        5 => "EUC_JIS_2004",
        6 => "UTF8",
        7 => "MULE_INTERNAL",
        8 => "LATIN1",
        9 => "LATIN2",
        10 => "LATIN3",
        11 => "LATIN4",
        12 => "LATIN5",
        13 => "LATIN6",
        14 => "LATIN7",
        15 => "LATIN8",
        16 => "LATIN9",
        17 => "LATIN10",
        20 => "WIN866",
        21 => "WIN874",
        22 => "KOI8R",
        23 => "WIN1251",
        24 => "WIN1252",
        25 => "ISO_8859_5",
        26 => "ISO_8859_6",
        27 => "ISO_8859_7",
        28 => "ISO_8859_8",
        29 => "WIN1250",
        30 => "WIN1253",
        31 => "WIN1254",
        32 => "WIN1255",
        33 => "KOI8U",
        34 => "SJIS",
        35 => "BIG5",
        36 => "GBK",
        37 => "UHC",
        38 => "GB18030",
        39 => "JOHAB",
        40 => "SHIFT_JIS_2004",
        other => return format!("ENCODING_{other}"),
    };
    name.to_owned()
}

/// Resolves a namespace name, falling back to the built-in OID mapping when
/// the server does not expose `pg_namespace` rows for implicit schemas.
fn schema_name(oid: u32, discovered: &str) -> String {
    if !discovered.is_empty() {
        return discovered.to_owned();
    }
    match oid {
        11 => "pg_catalog".to_owned(),
        99 => "pg_toast".to_owned(),
        2200 => "public".to_owned(),
        other => format!("schema_{other}"),
    }
}

fn split_acl(acl: &str) -> Vec<String> {
    crate::quote::parse_acl(acl)
}

fn none_if_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn push_owner(
    extras: &mut Vec<ExtraObject>,
    object_type: &str,
    object: &str,
    owner: &str,
    kind: EntryKind,
    section: Section,
    table: Option<String>,
) {
    if owner.is_empty() {
        return;
    }
    extras.push(ExtraObject {
        kind,
        section,
        name: object.to_owned(),
        table,
        sql: format!(
            "ALTER {object_type} {object} OWNER TO {};\n",
            quote_ident(owner)
        ),
        drop: None,
        drop_if_exists: None,
    });
}

fn push_comment(
    extras: &mut Vec<ExtraObject>,
    kind: EntryKind,
    section: Section,
    display: &str,
    target: &str,
    comment: &str,
    table: Option<String>,
) {
    if comment.is_empty() {
        return;
    }
    extras.push(ExtraObject {
        kind,
        section,
        name: display.to_owned(),
        table,
        sql: comment_statement(target, comment),
        drop: None,
        drop_if_exists: None,
    });
}

fn query_result(client: &mut Client, sql: &str) -> Result<QueryResult, DumpError> {
    let results = client.simple_query(sql)?;
    results
        .into_iter()
        .last()
        .ok_or_else(|| DumpError::Catalog("query returned no result".to_owned()))
}

fn decode_hex(text: &str) -> Result<Vec<u8>, DumpError> {
    if text.len() % 2 != 0 {
        return Err(DumpError::Catalog(
            "large object hex payload has an odd length".to_owned(),
        ));
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16).ok_or_else(|| {
            DumpError::Catalog("large object payload is not hexadecimal".to_owned())
        })?;
        let low = (pair[1] as char).to_digit(16).ok_or_else(|| {
            DumpError::Catalog("large object payload is not hexadecimal".to_owned())
        })?;
        out.push(((high << 4) | low) as u8);
    }
    Ok(out)
}

struct Rows {
    index: BTreeMap<String, usize>,
    rows: Vec<Vec<Option<String>>>,
}

impl Rows {
    fn fetch(client: &mut Client, sql: &str) -> Result<Self, DumpError> {
        let result = query_result(client, sql).map_err(|error| {
            if error.sqlstate() == Some("55P03") {
                return error;
            }
            DumpError::Catalog(format!("{error}\nwhile running catalog query:\n{sql}"))
        })?;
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

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    fn relation() -> Relation {
        Relation {
            schema: "public".to_owned(),
            name: "t".to_owned(),
            columns: vec![
                Column {
                    name: "id".to_owned(),
                    ..Column::default()
                },
                Column {
                    name: "name".to_owned(),
                    ..Column::default()
                },
            ],
            ..Relation::default()
        }
    }

    #[test]
    fn acl_arrays_are_split_in_both_forms() {
        assert_eq!(
            split_acl("{owner=arwdDxt/owner,=r/owner}"),
            ["owner=arwdDxt/owner", "=r/owner"]
        );
        assert_eq!(
            split_acl("owner=arwdDxt/owner =r/owner"),
            ["owner=arwdDxt/owner", "=r/owner"]
        );
        assert!(split_acl("{}").is_empty());
        assert_eq!(split_acl("{\"a b\"=r/owner}"), ["a b=r/owner"]);
    }

    #[test]
    fn namespace_names_fall_back_to_builtin_oids() {
        assert_eq!(schema_name(2200, ""), "public");
        assert_eq!(schema_name(11, ""), "pg_catalog");
        assert_eq!(schema_name(2200, "custom"), "custom");
        assert_eq!(schema_name(4242, ""), "schema_4242");
    }

    #[test]
    fn snapshot_statement_quotes_the_identifier() {
        assert_eq!(
            snapshot_statement("0001-1"),
            "SET TRANSACTION SNAPSHOT '0001-1'"
        );
    }

    #[test]
    fn serializable_snapshot_statement_is_deferrable() {
        assert_eq!(
            SERIALIZABLE_DEFERRABLE_BEGIN,
            "BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE"
        );
    }

    #[test]
    fn encoding_names_are_mapped() {
        assert_eq!(encoding_name(6), "UTF8");
        assert_eq!(encoding_name(0), "SQL_ASCII");
        assert_eq!(encoding_name(999), "ENCODING_999");
    }

    #[test]
    fn builtin_types_are_not_schema_qualified() {
        assert_eq!(format_type_rusty("pg_catalog", "int4", "N", "", -1), "int4");
        assert_eq!(format_type_rusty("pg_catalog", "text", "S", "", -1), "text");
    }

    #[test]
    fn user_types_are_schema_qualified() {
        assert_eq!(
            format_type_rusty("app", "mood", "E", "", -1),
            "\"app\".\"mood\""
        );
    }

    #[test]
    fn array_types_use_the_element_type() {
        assert_eq!(
            format_type_rusty("pg_catalog", "_int4", "A", "int4", -1),
            "int4[]"
        );
        assert_eq!(
            format_type_rusty("app", "_mood", "A", "mood", -1),
            "\"app\".\"mood\"[]"
        );
    }

    #[test]
    fn numeric_typmods_are_formatted() {
        let typmod = ((10 << 16) | 2) + 4;
        assert_eq!(
            format_type_rusty("pg_catalog", "numeric", "N", "", typmod),
            "numeric(10,2)"
        );
    }

    #[test]
    fn varchar_typmods_are_formatted() {
        assert_eq!(
            format_type_rusty("pg_catalog", "varchar", "S", "", 14),
            "varchar(10)"
        );
    }

    #[test]
    fn primary_key_definitions_use_column_names() {
        assert_eq!(
            rusty_constraint_definition(&relation(), ConstraintKind::PrimaryKey, "1 2", "", ""),
            Some("PRIMARY KEY (\"id\", \"name\")".to_owned())
        );
    }

    #[test]
    fn foreign_key_definitions_reference_the_table() {
        assert_eq!(
            rusty_constraint_definition(
                &relation(),
                ConstraintKind::ForeignKey,
                "1",
                "",
                "\"app\".\"users\""
            ),
            Some("FOREIGN KEY (\"id\") REFERENCES \"app\".\"users\"".to_owned())
        );
    }

    #[test]
    fn check_definitions_use_the_stored_source() {
        assert_eq!(
            rusty_constraint_definition(&relation(), ConstraintKind::Check, "", "id > 0", ""),
            Some("CHECK (id > 0)".to_owned())
        );
        assert_eq!(
            rusty_constraint_definition(&relation(), ConstraintKind::Check, "", "", ""),
            None
        );
    }

    #[test]
    fn index_definitions_list_columns() {
        assert_eq!(
            rusty_index_definition(&relation(), "idx", "btree", true, "2", "", ""),
            "CREATE UNIQUE INDEX \"idx\" ON \"public\".\"t\" USING btree (\"name\")"
        );
    }

    #[test]
    fn index_definitions_include_expressions_and_predicates() {
        assert_eq!(
            rusty_index_definition(
                &relation(),
                "idx",
                "btree",
                false,
                "0",
                "lower(name)",
                "id > 0"
            ),
            "CREATE INDEX \"idx\" ON \"public\".\"t\" USING btree (lower(name)) WHERE id > 0"
        );
    }

    #[test]
    fn trigger_definitions_encode_timing_events_and_level() {
        assert_eq!(
            rusty_trigger_definition("public", "t", "trg", 2 | 1 | 4, "public", "f"),
            "CREATE TRIGGER \"trg\" BEFORE INSERT ON \"public\".\"t\" FOR EACH ROW EXECUTE FUNCTION \"public\".\"f\"()"
        );
    }

    #[test]
    fn trigger_definitions_support_multiple_events() {
        let definition = rusty_trigger_definition("public", "t", "trg", 16 | 8, "public", "f");
        assert!(definition.starts_with("CREATE TRIGGER \"trg\" AFTER UPDATE OR DELETE"));
        assert!(definition.ends_with("FOR EACH STATEMENT EXECUTE FUNCTION \"public\".\"f\"()"));
    }
}

const DATABASE_SQL: &str = r#"
SELECT d.datname AS "name",
       d.encoding AS "encoding_code",
       pg_get_userbyid(d.datdba) AS "owner",
       d.datacl AS "acl",
       coalesce(shobj_description(d.oid, 'pg_database'), '') AS "comment",
       d.datcollate AS "collate",
       d.datctype AS "ctype"
FROM pg_catalog.pg_database d
WHERE d.datname = pg_catalog.current_database()
"#;

const DATABASE_RUSTY_SQL: &str = r#"
SELECT d.datname AS "name",
       d.encoding AS "encoding_code",
       coalesce(u.rolname::text, '') AS "owner",
       d.datacl AS "acl",
       '' AS "comment",
       '' AS "collate",
       '' AS "ctype"
FROM pg_catalog.pg_database d
LEFT JOIN pg_catalog.pg_authid u ON u.oid = d.datdba
WHERE d.datallowconn AND NOT d.datistemplate
ORDER BY d.oid
LIMIT 1
"#;

const SCHEMAS_SQL: &str = r#"
SELECT n.nspname AS "name",
       pg_get_userbyid(n.nspowner) AS "owner",
       n.nspacl AS "acl",
       coalesce(obj_description(n.oid, 'pg_namespace'), '') AS "comment"
FROM pg_catalog.pg_namespace n
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname
"#;

const SCHEMAS_RUSTY_SQL: &str = r#"
SELECT n.nspname::text AS "name",
       coalesce(u.rolname::text, '') AS "owner",
       n.nspacl AS "acl",
       '' AS "comment"
FROM pg_catalog.pg_namespace n
LEFT JOIN pg_catalog.pg_authid u ON u.oid = n.nspowner
WHERE n.nspname::text NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname::text NOT LIKE 'pg_toast%'
  AND n.nspname::text NOT LIKE 'pg_temp_%'
ORDER BY n.nspname::text
"#;

const EXTENSIONS_SQL: &str = r#"
SELECT e.extname AS "name",
       n.nspname AS "schema",
       coalesce(obj_description(e.oid, 'pg_extension'), '') AS "comment"
FROM pg_catalog.pg_extension e
JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
WHERE e.extname <> 'plpgsql'
ORDER BY e.extname
"#;

const EXTENSIONS_RUSTY_SQL: &str = r#"
SELECT e.extname AS "name",
       n.nspname AS "schema",
       '' AS "comment"
FROM pg_catalog.pg_extension e
JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
WHERE e.extname::text <> 'plpgsql'
ORDER BY e.extname::text
"#;

const ENUM_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS "oid",
       n.nspname AS "schema",
       t.typname AS "name",
       pg_get_userbyid(t.typowner) AS "owner",
       t.typacl AS "acl",
       coalesce(obj_description(t.oid, 'pg_type'), '') AS "comment",
       (SELECT string_agg(ordered.label, E'\n') FROM
          (SELECT e.enumlabel AS "label" FROM pg_catalog.pg_enum e
           WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder) ordered) AS "labels"
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE t.typtype = 'e'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype::text = 'e')
ORDER BY t.oid
"#;

const ENUM_TYPES_RUSTY_SQL: &str = r#"
SELECT t.oid::text AS "oid",
       coalesce(n.nspname::text, '') AS "schema",
       t.typnamespace::text AS namespace_oid,
       t.typname::text AS "name",
       '' AS "owner",
       '' AS "acl",
       e.enumlabel::text AS "label"
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_enum e ON e.enumtypid = t.oid
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE coalesce(n.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_toast%'
ORDER BY t.oid, e.enumsortorder
"#;

const COMPOSITE_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS "oid",
       n.nspname AS "schema",
       t.typname AS "name",
       pg_get_userbyid(t.typowner) AS "owner",
       t.typacl AS "acl",
       coalesce(obj_description(t.oid, 'pg_type'), '') AS "comment"
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
JOIN pg_catalog.pg_class c ON c.oid = t.typrelid
WHERE t.typtype = 'c'
  AND c.relkind = 'c'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype::text = 'e')
ORDER BY t.oid
"#;

const COMPOSITE_FIELDS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       t.typname AS "name",
       a.attname AS "field",
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS "type_name"
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_type t ON t.typrelid = c.oid
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE c.relkind = 'c' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY n.nspname, t.typname, a.attnum
"#;

const DOMAIN_TYPES_SQL: &str = r#"
SELECT t.oid::bigint AS "oid",
       n.nspname AS "schema",
       t.typname AS "name",
       pg_get_userbyid(t.typowner) AS "owner",
       t.typacl AS "acl",
       coalesce(obj_description(t.oid, 'pg_type'), '') AS "comment",
       pg_catalog.format_type(t.typbasetype, t.typtypmod) AS "base_type",
       t.typnotnull AS "not_null",
       coalesce(t.typdefault::text, '') AS "default_expr"
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE t.typtype = 'd'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype::text = 'e')
ORDER BY t.oid
"#;

const DOMAIN_CONSTRAINTS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       t.typname AS "name",
       con.conname AS "constraint_name",
       pg_get_constraintdef(con.oid, true) AS "definition",
       coalesce(obj_description(con.oid, 'pg_constraint'), '') AS "comment"
FROM pg_catalog.pg_constraint con
JOIN pg_catalog.pg_type t ON t.oid = con.contypid
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE con.contype = 'c'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, t.typname, con.conname
"#;

const SEQUENCES_SQL: &str = r#"
SELECT c.oid::bigint AS "oid",
       n.nspname AS "schema",
       c.relname AS "name",
       pg_get_userbyid(c.relowner) AS "owner",
       c.relacl AS "acl",
       coalesce(obj_description(c.oid, 'pg_class'), '') AS "comment",
       s.seqstart AS "start",
       s.seqincrement AS "increment",
       s.seqmin AS "min",
       s.seqmax AS "max",
       s.seqcache AS "cache",
       s.seqcycle AS "cycle",
       coalesce((SELECT pn.nspname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype::text IN ('a', 'i')
                 LIMIT 1), '') AS "owned_by_schema",
       coalesce((SELECT pc.relname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype::text IN ('a', 'i')
                 LIMIT 1), '') AS "owned_by_table",
       coalesce((SELECT pa.attname FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_attribute pa ON pa.attrelid = d.refobjid AND pa.attnum = d.refobjsubid
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                   AND d.refclassid = 'pg_class'::regclass AND d.deptype::text IN ('a', 'i')
                 LIMIT 1), '') AS "owned_by_column",
       EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
               WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                 AND d.deptype::text = 'i') AS "identity",
       coalesce((SELECT ps.last_value::text FROM pg_catalog.pg_sequences ps
                 WHERE ps.schemaname = n.nspname AND ps.sequencename = c.relname), '') AS "last_value"
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_sequence s ON s.seqrelid = c.oid
WHERE c.relkind::text = 'S'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname
"#;

const SEQUENCES_RUSTY_SQL: &str = r#"
SELECT c.oid::text AS "oid",
       coalesce(n.nspname::text, '') AS "schema",
       c.relnamespace::text AS namespace_oid,
       c.relname AS "name",
       coalesce(u.rolname::text, '') AS "owner",
       c.relacl AS "acl",
       '' AS "comment",
       1 AS "start",
       1 AS "increment",
       1 AS "min",
       1000 AS "max",
       1 AS "cache",
       false AS "cycle",
       coalesce((SELECT pn.nspname::text FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace
                 WHERE d.objid = c.oid AND d.refobjsubid > 0 LIMIT 1), '') AS "owned_by_schema",
       coalesce((SELECT pc.relnamespace::text FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 WHERE d.objid = c.oid AND d.refobjsubid > 0 LIMIT 1), '') AS owned_by_namespace_oid,
       coalesce((SELECT pc.relname::text FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_class pc ON pc.oid = d.refobjid
                 WHERE d.objid = c.oid AND d.refobjsubid > 0 LIMIT 1), '') AS "owned_by_table",
       coalesce((SELECT pa.attname::text FROM pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_attribute pa ON pa.attrelid = d.refobjid AND pa.attnum = d.refobjsubid
                 WHERE d.objid = c.oid AND d.refobjsubid > 0 LIMIT 1), '') AS "owned_by_column",
       false AS "identity",
       '' AS "last_value"
FROM pg_catalog.pg_class c
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_authid u ON u.oid = c.relowner
WHERE c.relkind::text = 'S'
  AND coalesce(n.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_toast%'
ORDER BY coalesce(n.nspname::text, ''), c.relname
"#;

const RELATIONS_SQL: &str = r#"
SELECT c.oid::bigint AS "oid",
       n.nspname AS "schema",
       c.relname AS "name",
       c.relkind::text AS "relkind",
       pg_get_userbyid(c.relowner) AS "owner",
       c.relacl AS "acl",
       coalesce(obj_description(c.oid, 'pg_class'), '') AS "comment",
       CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid, true) ELSE '' END AS "definition",
       CASE WHEN c.relispartition THEN pg_get_expr(c.relpartbound, c.oid, true) ELSE '' END AS "partition_bound",
       CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) ELSE '' END AS "partition_key",
       coalesce((SELECT pn.nspname FROM pg_catalog.pg_inherits i
                 JOIN pg_catalog.pg_class pc ON pc.oid = i.inhparent
                 JOIN pg_catalog.pg_namespace pn ON pn.oid = pc.relnamespace
                 WHERE i.inhrelid = c.oid LIMIT 1), '') AS "parent_schema",
       coalesce((SELECT pc.relname FROM pg_catalog.pg_inherits i
                 JOIN pg_catalog.pg_class pc ON pc.oid = i.inhparent
                 WHERE i.inhrelid = c.oid LIMIT 1), '') AS "parent_table",
       coalesce((SELECT s.srvname FROM pg_catalog.pg_foreign_table ft
                 JOIN pg_catalog.pg_foreign_server s ON s.oid = ft.ftserver
                 WHERE ft.ftrelid = c.oid), '') AS "foreign_server",
       EXISTS (SELECT 1 FROM pg_catalog.pg_extension e
               WHERE c.oid = ANY(e.extconfig)) AS "extension_config",
       c.relrowsecurity AS "row_security",
       c.relforcerowsecurity AS "force_row_security"
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind::text IN ('r', 'p', 'f', 'v', 'm')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
  AND (NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
    OR c.oid IN (SELECT unnest(e.extconfig) FROM pg_catalog.pg_extension e))
ORDER BY n.nspname, c.relname
"#;

const RELATIONS_RUSTY_SQL: &str = r#"
SELECT c.oid::text AS "oid",
       coalesce(n.nspname::text, '') AS "schema",
       c.relnamespace::text AS namespace_oid,
       c.relname AS "name",
       c.relkind::text AS "relkind",
       coalesce(u.rolname::text, '') AS "owner",
       c.relacl AS "acl",
       '' AS "comment",
       coalesce((SELECT rw.ev_action FROM pg_catalog.pg_rewrite rw
                 WHERE rw.ev_class = c.oid AND rw.ev_action IS NOT NULL LIMIT 1), '') AS "definition",
       '' AS "partition_bound",
       '' AS "partition_key",
       '' AS "parent_schema",
       '' AS "parent_table",
       '' AS "foreign_server",
       false AS "extension_config",
       c.relrowsecurity AS "row_security",
       c.relforcerowsecurity AS "force_row_security"
FROM pg_catalog.pg_class c
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_authid u ON u.oid = c.relowner
WHERE c.relkind::text IN ('r', 'p', 'f', 'v', 'm')
  AND coalesce(n.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_toast%'
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_temp_%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY coalesce(n.nspname::text, ''), c.relname
"#;

const COLUMNS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       a.attname AS "name",
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS "type_name",
       a.attnotnull AS "not_null",
       coalesce(pg_get_expr(d.adbin, d.adrelid, true), '') AS "default_expr",
       a.attidentity::text AS "identity",
       a.attgenerated::text AS "generated",
       coalesce(col_description(a.attrelid, a.attnum), '') AS "comment",
       a.attacl AS "acl",
       coalesce(pg_get_serial_sequence(
           quote_ident(n.nspname) || '.' || quote_ident(c.relname), a.attname), '') AS "serial_sequence"
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
WHERE a.attnum > 0
  AND NOT a.attisdropped
  AND c.relkind::text IN ('r', 'p', 'f', 'm', 'v')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
  AND (NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend dep
      WHERE dep.classid = 'pg_class'::regclass AND dep.objid = c.oid AND dep.deptype = 'e')
    OR c.oid IN (SELECT unnest(e.extconfig) FROM pg_catalog.pg_extension e))
ORDER BY n.nspname, c.relname, a.attnum
"#;

const COLUMNS_RUSTY_SQL: &str = r#"
SELECT coalesce(n.nspname::text, '') AS "schema",
       c.relnamespace::text AS namespace_oid,
       c.relname AS "table_name",
       a.attname AS "name",
       '' AS "type_name",
       a.attnotnull AS "not_null",
       coalesce(d.adbin::text, '') AS "default_expr",
       '' AS "identity",
       '' AS "generated",
       '' AS "comment",
       a.attacl AS "acl",
       '' AS "serial_sequence",
       coalesce(tn.nspname::text, '') AS "type_schema",
       t.typnamespace::text AS type_namespace_oid,
       t.typname AS "base_type",
       t.typcategory::text AS "type_category",
       coalesce(et.typname::text, '') AS "element_type",
       coalesce(a.atttypmod, -1) AS "type_mod"
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace
LEFT JOIN pg_catalog.pg_type et ON et.oid = t.typelem
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
WHERE a.attnum > 0
  AND NOT a.attisdropped
  AND c.relkind::text IN ('r', 'p', 'f', 'm', 'v')
  AND coalesce(n.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_toast%'
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_temp_%'
ORDER BY coalesce(n.nspname::text, ''), c.relname, a.attnum
"#;

const CONSTRAINTS_SQL: &str = r#"

SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       con.conname AS "name",
       con.contype::text AS "kind",
       pg_get_constraintdef(con.oid, true) AS "definition",
       coalesce(obj_description(con.oid, 'pg_constraint'), '') AS "comment",
       coalesce(fn.nspname || '.' || fc.relname, '') AS "referenced_table"
FROM pg_catalog.pg_constraint con
JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_class fc ON fc.oid = con.confrelid
LEFT JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace
WHERE con.contype::text IN ('p', 'u', 'f', 'c', 'x')
  AND con.conparentid = 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_constraint'::regclass AND d.objid = con.oid AND d.deptype::text = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname, con.conname
"#;

const CONSTRAINTS_RUSTY_SQL: &str = r#"
SELECT coalesce(n.nspname::text, '') AS "schema",
       c.relnamespace::text AS namespace_oid,
       c.relname AS "table_name",
       con.conname AS "name",
       con.contype::text AS "kind",
       '' AS "definition",
       '' AS "comment",
       coalesce(fn.nspname::text, '') AS "referenced_schema",
       fc.relnamespace::text AS referenced_namespace_oid,
       coalesce(fc.relname::text, '') AS "referenced_table",
       coalesce(con.conkey::text, '') AS "conkey",
       coalesce(con.consrc::text, '') AS "consrc"
FROM pg_catalog.pg_constraint con
JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_class fc ON fc.oid = con.confrelid
LEFT JOIN pg_catalog.pg_namespace fn ON fn.oid = fc.relnamespace
WHERE con.contype::text IN ('p', 'u', 'f', 'c', 'x')
  AND coalesce(n.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(n.nspname::text, '') NOT LIKE 'pg_toast%'
ORDER BY coalesce(n.nspname::text, ''), c.relname, con.conname
"#;

const INDEXES_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       ic.relname AS "name",
       pg_get_indexdef(i.indexrelid) AS "definition",
       coalesce(obj_description(i.indexrelid, 'pg_class'), '') AS "comment",
       pg_get_userbyid(ic.relowner) AS "owner"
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
      WHERE d.classid = 'pg_class'::regclass AND d.objid = i.indexrelid AND d.deptype::text = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname, ic.relname
"#;

const INDEXES_RUSTY_SQL: &str = r#"
SELECT coalesce(tn.nspname::text, '') AS "schema",
       tc.relnamespace::text AS namespace_oid,
       tc.relname AS "table_name",
       ic.relname AS "name",
       '' AS "definition",
       '' AS "comment",
       coalesce(u.rolname::text, '') AS "owner",
       coalesce(am.amname::text, 'btree') AS "access_method",
       i.indisunique AS "is_unique",
       i.indisprimary AS "is_primary",
       coalesce(i.indkey::text, '') AS "indkey",
       coalesce(i.indexprs::text, '') AS "indexprs",
       coalesce(i.indpred::text, '') AS "indpred"
FROM pg_catalog.pg_index i
JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
JOIN pg_catalog.pg_class tc ON tc.oid = i.indrelid
LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid = tc.relnamespace
LEFT JOIN pg_catalog.pg_authid u ON u.oid = ic.relowner
LEFT JOIN pg_catalog.pg_am am ON am.oid = i.indam
WHERE i.indisvalid
  AND NOT i.indisprimary
  AND coalesce(tn.nspname::text, '') NOT IN ('pg_catalog', 'information_schema')
  AND coalesce(tn.nspname::text, '') NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_constraint con WHERE con.conindid = i.indexrelid)
ORDER BY coalesce(tn.nspname::text, ''), tc.relname, ic.relname
"#;

const FUNCTIONS_SQL: &str = r#"
SELECT p.oid::bigint AS "oid",
       n.nspname AS "schema",
       p.proname AS "name",
       pg_get_function_identity_arguments(p.oid) AS "arguments",
       pg_get_userbyid(p.proowner) AS "owner",
       p.proacl AS "acl",
       coalesce(obj_description(p.oid, 'pg_proc'), '') AS "comment",
       pg_get_functiondef(p.oid) AS "definition",
       p.prokind::text AS "kind"
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE p.prokind::text IN ('f', 'p')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype::text = 'e')
ORDER BY p.oid
"#;

const TYPE_NAMES_RUSTY_SQL: &str = r#"
SELECT t.oid::text AS "oid",
       n.nspname AS "schema",
       t.typname AS "name",
       t.typcategory::text AS "category",
       coalesce(et.typname::text, '') AS "element_type"
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
LEFT JOIN pg_catalog.pg_type et ON et.oid = t.typelem
ORDER BY t.oid
"#;

const FUNCTIONS_RUSTY_SQL: &str = r#"
SELECT p.oid::text AS "oid",
       n.nspname::text AS "schema",
       p.proname::text AS "name",
       coalesce(u.rolname::text, '') AS "owner",
       p.proacl AS "acl",
       p.prorettype::text AS "rettype",
       p.proargtypes AS "argtypes",
       p.prosrc AS "source",
       p.prokind::text AS "kind"
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
LEFT JOIN pg_catalog.pg_authid u ON u.oid = p.proowner
WHERE p.prokind::text IN ('f', 'p')
  AND n.nspname::text NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname::text NOT LIKE 'pg_toast%'
ORDER BY p.oid
"#;

const TRIGGERS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       t.tgname AS "name",
       pg_get_triggerdef(t.oid, true) AS "definition",
       coalesce(obj_description(t.oid, 'pg_trigger'), '') AS "comment"
FROM pg_catalog.pg_trigger t
JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE NOT t.tgisinternal
  AND t.tgparentid = 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_trigger'::regclass AND d.objid = t.oid AND d.deptype::text = 'e')
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname, t.tgname
"#;

const TRIGGERS_RUSTY_SQL: &str = r#"
SELECT n.nspname::text AS "schema",
       c.relname::text AS "table_name",
       t.tgname::text AS "name",
       '' AS "definition",
       '' AS "comment",
       t.tgtype AS "tgtype",
       t.tgenabled::text AS "enabled",
       pn.nspname::text AS "function_schema",
       p.proname::text AS "function_name"
FROM pg_catalog.pg_trigger t
JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace
WHERE NOT t.tgisinternal
  AND n.nspname::text NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname::text NOT LIKE 'pg_toast%'
ORDER BY n.nspname::text, c.relname::text, t.tgname::text
"#;

const RULES_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       r.rulename AS "name",
       pg_get_ruledef(r.oid, true) AS "definition",
       r.ev_enabled::text AS "enabled",
       coalesce(obj_description(r.oid, 'pg_rewrite'), '') AS "comment"
FROM pg_catalog.pg_rewrite r
JOIN pg_catalog.pg_class c ON c.oid = r.ev_class
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE r.rulename <> '_RETURN'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_rewrite'::regclass AND d.objid = r.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname, r.rulename
"#;

const LARGE_OBJECTS_SQL: &str = r#"
SELECT m.oid::bigint AS "oid",
       pg_get_userbyid(m.lomowner) AS "owner",
       m.lomacl AS "acl",
       coalesce(obj_description(m.oid, 'pg_largeobject'), '') AS "comment"
FROM pg_catalog.pg_largeobject_metadata m
ORDER BY m.oid
"#;

const POLICIES_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "table_name",
       p.polname AS "name",
       p.polpermissive AS "permissive",
       p.polcmd::text AS "command",
       coalesce((SELECT string_agg(CASE WHEN r = 0::oid THEN 'PUBLIC'
                                       ELSE quote_ident(pg_get_userbyid(r)) END,
                                  ', ' ORDER BY r)
                 FROM unnest(p.polroles) r), 'PUBLIC') AS "roles",
       coalesce(pg_get_expr(p.polqual, p.polrelid), '') AS "using_expr",
       coalesce(pg_get_expr(p.polwithcheck, p.polrelid), '') AS "check_expr",
       coalesce(obj_description(p.oid, 'pg_policy'), '') AS "comment"
FROM pg_catalog.pg_policy p
JOIN pg_catalog.pg_class c ON c.oid = p.polrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_policy'::regclass AND d.objid = p.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname, p.polname
"#;

const PUBLICATIONS_SQL: &str = r#"
SELECT p.pubname AS "name",
       pg_get_userbyid(p.pubowner) AS "owner",
       p.puballtables AS "all_tables",
       p.pubinsert AS "do_insert",
       p.pubupdate AS "do_update",
       p.pubdelete AS "do_delete",
       p.pubtruncate AS "do_truncate",
       coalesce(obj_description(p.oid, 'pg_publication'), '') AS "comment",
       coalesce((SELECT string_agg(quote_ident(n.nspname) || '.' || quote_ident(c.relname),
                                  ', ' ORDER BY n.nspname, c.relname)
                 FROM pg_catalog.pg_publication_rel pr
                 JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE pr.prpubid = p.oid), '') AS "tables"
FROM pg_catalog.pg_publication p
ORDER BY p.pubname
"#;

const SUBSCRIPTIONS_SQL: &str = r#"
SELECT s.subname AS "name",
       pg_get_userbyid(s.subowner) AS "owner",
       s.subenabled AS "enabled",
       s.subconninfo AS "conninfo",
       coalesce(s.subslotname::text, '') AS "slot",
       coalesce((SELECT string_agg(quote_ident(p), ', ' ORDER BY p)
                 FROM unnest(s.subpublications) p), '') AS "publications",
       coalesce(obj_description(s.oid, 'pg_subscription'), '') AS "comment"
FROM pg_catalog.pg_subscription s
WHERE s.subdbid = (SELECT oid FROM pg_catalog.pg_database
                   WHERE datname = pg_catalog.current_database())
ORDER BY s.subname
"#;

const COLLATIONS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.collname AS "name",
       pg_get_userbyid(c.collowner) AS "owner",
       c.collprovider::text AS "provider",
       coalesce(c.collcollate::text, '') AS "collate",
       coalesce(c.collctype::text, '') AS "ctype",
       coalesce(c.colllocale::text, '') AS "locale",
       coalesce(c.collicurules::text, '') AS "rules",
       coalesce(obj_description(c.oid, 'pg_collation'), '') AS "comment"
FROM pg_catalog.pg_collation c
JOIN pg_catalog.pg_namespace n ON n.oid = c.collnamespace
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_collation'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.collname
"#;

const STATISTICS_SQL: &str = r#"
SELECT n.nspname AS "schema",
       s.stxname AS "name",
       coalesce(c.relname::text, '') AS "table_name",
       pg_get_userbyid(s.stxowner) AS "owner",
       coalesce(pg_get_statisticsobjdef(s.oid), '') AS "definition",
       coalesce(obj_description(s.oid, 'pg_statistic_ext'), '') AS "comment"
FROM pg_catalog.pg_statistic_ext s
JOIN pg_catalog.pg_namespace n ON n.oid = s.stxnamespace
LEFT JOIN pg_catalog.pg_class c ON c.oid = s.stxrelid
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_statistic_ext'::regclass AND d.objid = s.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, s.stxname
"#;

const STORAGE_SQL: &str = r#"
SELECT n.nspname AS "schema",
       c.relname AS "name",
       c.relkind::text AS "relkind",
       array_to_string(c.reloptions, ', ') AS "options",
       coalesce(tn.nspname::text, '') AS "table_schema",
       coalesce(tc.relname::text, '') AS "table_name"
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid
LEFT JOIN pg_catalog.pg_class tc ON tc.oid = i.indrelid
LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid = tc.relnamespace
WHERE c.reloptions IS NOT NULL
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype::text = 'e')
ORDER BY n.nspname, c.relname
"#;

const SECURITY_LABELS_SQL: &str = r#"
SELECT 'TABLE ' || quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS "target",
       quote_ident(n.nspname) || '.' || quote_ident(c.relname) AS "table_name",
       l.provider, l.label
FROM pg_catalog.pg_seclabel l
JOIN pg_catalog.pg_class c ON c.oid = l.objoid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE l.classoid = 'pg_class'::regclass AND l.objsubid = 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
UNION ALL
SELECT 'COLUMN ' || quote_ident(n.nspname) || '.' || quote_ident(c.relname) || '.' || quote_ident(a.attname),
       quote_ident(n.nspname) || '.' || quote_ident(c.relname),
       l.provider, l.label
FROM pg_catalog.pg_seclabel l
JOIN pg_catalog.pg_class c ON c.oid = l.objoid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = l.objsubid
WHERE l.classoid = 'pg_class'::regclass AND l.objsubid > 0
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
UNION ALL
SELECT 'SCHEMA ' || quote_ident(n.nspname), '', l.provider, l.label
FROM pg_catalog.pg_seclabel l
JOIN pg_catalog.pg_namespace n ON n.oid = l.objoid
WHERE l.classoid = 'pg_namespace'::regclass
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
UNION ALL
SELECT 'FUNCTION ' || quote_ident(n.nspname) || '.' || quote_ident(p.proname)
       || '(' || pg_get_function_identity_arguments(p.oid) || ')', '', l.provider, l.label
FROM pg_catalog.pg_seclabel l
JOIN pg_catalog.pg_proc p ON p.oid = l.objoid
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE l.classoid = 'pg_proc'::regclass
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
UNION ALL
SELECT 'TYPE ' || quote_ident(n.nspname) || '.' || quote_ident(t.typname), '', l.provider, l.label
FROM pg_catalog.pg_seclabel l
JOIN pg_catalog.pg_type t ON t.oid = l.objoid
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
WHERE l.classoid = 'pg_type'::regclass
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
ORDER BY 1
"#;

const EVENT_TRIGGERS_SQL: &str = r#"
SELECT e.evtname AS "name",
       pg_get_userbyid(e.evtowner) AS "owner",
       e.evtevent AS "event",
       e.evtenabled::text AS "enabled",
       coalesce((SELECT string_agg(quote_literal(t), ', ' ORDER BY t)
                 FROM unnest(e.evttags) t), '') AS "tags",
       quote_ident(pn.nspname) || '.' || quote_ident(p.proname)
       || '(' || pg_get_function_identity_arguments(p.oid) || ')' AS "function",
       coalesce(obj_description(e.oid, 'pg_event_trigger'), '') AS "comment"
FROM pg_catalog.pg_event_trigger e
JOIN pg_catalog.pg_proc p ON p.oid = e.evtfoid
JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace
WHERE NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_depend d
      WHERE d.classid = 'pg_event_trigger'::regclass AND d.objid = e.oid AND d.deptype::text = 'e')
ORDER BY e.evtname
"#;

const FOREIGN_SERVERS_SQL: &str = r#"
SELECT s.srvname AS "name",
       pg_get_userbyid(s.srvowner) AS "owner",
       f.fdwname AS "fdw",
       coalesce(s.srvtype::text, '') AS "server_type",
       coalesce(s.srvversion::text, '') AS "version",
       coalesce((SELECT string_agg(quote_ident(split_part(o, '=', 1)) || ' '
                                  || quote_literal(substr(o, strpos(o, '=') + 1)),
                                  ', ' ORDER BY o)
                 FROM unnest(s.srvoptions) o), '') AS "options",
       coalesce(obj_description(s.oid, 'pg_foreign_server'), '') AS "comment"
FROM pg_catalog.pg_foreign_server s
JOIN pg_catalog.pg_foreign_data_wrapper f ON f.oid = s.srvfdw
ORDER BY s.srvname
"#;

const USER_MAPPINGS_SQL: &str = r#"
SELECT s.srvname AS "server",
       CASE WHEN u.umuser = 0::oid THEN '' ELSE pg_get_userbyid(u.umuser) END AS "username",
       coalesce((SELECT string_agg(quote_ident(split_part(o, '=', 1)) || ' '
                                  || quote_literal(substr(o, strpos(o, '=') + 1)),
                                  ', ' ORDER BY o)
                 FROM unnest(u.umoptions) o), '') AS "options"
FROM pg_catalog.pg_user_mapping u
JOIN pg_catalog.pg_foreign_server s ON s.oid = u.umserver
ORDER BY s.srvname, u.umuser
"#;
