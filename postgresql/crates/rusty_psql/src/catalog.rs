//! SQL generated for psql's catalog meta-commands.
//!
//! Each catalog command maps to standard PostgreSQL catalog queries. Patterns
//! are filtered by the terminal after the rows arrive, so they never appear in
//! the SQL. [`catalog_query`] is the single mapping from [`MetaCommand`] to a
//! [`CatalogQuery`].

use crate::meta::{MetaCommand, RelationKind};

/// The SQL for one catalog meta-command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogQuery {
    /// One self-contained query.
    Single(String),
    /// A relation description: an existence check followed by the column query.
    Describe {
        /// Query returning the relation OID and kind when the relation exists.
        check: String,
        /// Query describing the columns.
        columns: String,
        /// Schema from the command, if it was qualified.
        schema: Option<String>,
        /// Relation name.
        name: String,
    },
    /// A query with a fallback for servers that lack a catalog function used by
    /// the primary query.
    Fallback {
        /// Stock PostgreSQL query.
        primary: String,
        /// Query that uses only columns available on Rusty PostgreSQL.
        fallback: String,
    },
}

/// Returns the SQL for a catalog meta-command, or `None` for commands handled
/// entirely by the terminal.
#[must_use]
pub fn catalog_query(command: &MetaCommand) -> Option<CatalogQuery> {
    let single = match command {
        MetaCommand::ListDatabases { verbose } => list_databases(*verbose),
        MetaCommand::ListRelations {
            kind,
            verbose,
            system,
            ..
        } => list_relations(*kind, *verbose, *system),
        MetaCommand::Describe {
            verbose,
            system,
            name: None,
        } => all_relations(*verbose, *system),
        MetaCommand::Describe {
            verbose,
            name: Some(name),
            ..
        } => {
            let (schema, relation) = crate::meta::parse_relation_name(name);
            return Some(CatalogQuery::Describe {
                check: describe_kind(schema.as_deref(), &relation),
                columns: describe_columns(schema.as_deref(), &relation, *verbose),
                schema,
                name: relation,
            });
        }
        MetaCommand::ListSchemas { verbose, .. } => list_schemas(*verbose),
        MetaCommand::ListRoles { verbose, .. } => list_roles(*verbose),
        MetaCommand::ListFunctions { verbose, .. } => {
            return Some(CatalogQuery::Fallback {
                primary: list_functions_postgres(*verbose),
                fallback: list_functions(*verbose),
            });
        }
        MetaCommand::ListExtensions { verbose, .. } => list_extensions(*verbose),
        MetaCommand::ListPrivileges { .. } => list_privileges(),
        MetaCommand::ListComments { .. } => list_comments(),
        MetaCommand::ListTypes { verbose, .. } => list_types(*verbose),
        MetaCommand::ListDomains { verbose, .. } => list_domains(*verbose),
        _ => return None,
    };
    Some(CatalogQuery::Single(single))
}

/// Title psql shows above a catalog command's table, if any.
#[must_use]
pub fn catalog_title(command: &MetaCommand) -> Option<&'static str> {
    match command {
        MetaCommand::ListDatabases { .. } => Some("List of databases"),
        MetaCommand::ListRelations { kind, .. } => Some(match kind {
            RelationKind::Table => "List of tables",
            RelationKind::Index => "List of indexes",
            RelationKind::Sequence => "List of sequences",
            RelationKind::View => "List of views",
            RelationKind::MaterializedView => "List of materialized views",
        }),
        MetaCommand::Describe { name: None, .. } => Some("List of relations"),
        MetaCommand::ListSchemas { .. } => Some("List of schemas"),
        MetaCommand::ListRoles { .. } => Some("List of roles"),
        MetaCommand::ListFunctions { .. } => Some("List of functions"),
        MetaCommand::ListExtensions { .. } => Some("List of installed extensions"),
        MetaCommand::ListPrivileges { .. } => Some("Access privileges"),
        MetaCommand::ListComments { .. } => Some("Object descriptions"),
        MetaCommand::ListTypes { .. } => Some("List of data types"),
        MetaCommand::ListDomains { .. } => Some("List of domains"),
        _ => None,
    }
}

/// Plural noun for the "Did not find any ..." message psql prints instead of
/// an empty table, for the commands that use it.
#[must_use]
pub fn catalog_not_found_noun(command: &MetaCommand) -> Option<&'static str> {
    match command {
        MetaCommand::ListRelations { kind, .. } => Some(match kind {
            RelationKind::Table => "tables",
            RelationKind::Index => "indexes",
            RelationKind::Sequence => "sequences",
            RelationKind::View => "views",
            RelationKind::MaterializedView => "materialized views",
        }),
        MetaCommand::Describe { name: None, .. } => Some("relations"),
        _ => None,
    }
}

/// Quotes `value` as a SQL string literal.
#[must_use]
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quotes `value` as a SQL identifier.
#[must_use]
pub fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// `\l` and `\l+`.
#[must_use]
pub fn list_databases(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT d.datname AS \"Name\", r.rolname AS \"Owner\", \
         CASE d.encoding WHEN 0 THEN 'SQL_ASCII' WHEN 1 THEN 'EUC_JP' \
         WHEN 2 THEN 'EUC_CN' WHEN 3 THEN 'EUC_KR' WHEN 4 THEN 'EUC_TW' \
         WHEN 5 THEN 'EUC_JIS_2004' WHEN 6 THEN 'UTF8' WHEN 7 THEN 'MULE_INTERNAL' \
         WHEN 8 THEN 'LATIN1' WHEN 9 THEN 'LATIN2' WHEN 10 THEN 'LATIN3' \
         WHEN 11 THEN 'LATIN4' WHEN 12 THEN 'LATIN5' WHEN 13 THEN 'LATIN6' \
         WHEN 14 THEN 'LATIN7' WHEN 15 THEN 'LATIN8' WHEN 16 THEN 'LATIN9' \
         WHEN 17 THEN 'LATIN10' WHEN 18 THEN 'WIN1256' WHEN 19 THEN 'WIN1258' \
         WHEN 20 THEN 'WIN866' WHEN 21 THEN 'WIN874' WHEN 22 THEN 'KOI8R' \
         WHEN 23 THEN 'WIN1251' WHEN 24 THEN 'WIN1252' WHEN 25 THEN 'ISO_8859_5' \
         WHEN 26 THEN 'ISO_8859_6' WHEN 27 THEN 'ISO_8859_7' WHEN 28 THEN 'ISO_8859_8' \
         WHEN 29 THEN 'WIN1250' WHEN 30 THEN 'WIN1253' WHEN 31 THEN 'WIN1254' \
         WHEN 32 THEN 'WIN1255' WHEN 33 THEN 'WIN1257' WHEN 34 THEN 'KOI8U' \
         WHEN 35 THEN 'SJIS' WHEN 36 THEN 'BIG5' WHEN 37 THEN 'GBK' \
         WHEN 38 THEN 'UHC' WHEN 39 THEN 'GB18030' WHEN 40 THEN 'JOHAB' \
         ELSE 'UTF8' END AS \"Encoding\", \
         d.datcollate AS \"Collate\", d.datctype AS \"Ctype\"",
    );
    if verbose {
        sql.push_str(
            ", d.datconnlimit AS \"Connection limit\", \
             d.datistemplate AS \"Is template\", d.datallowconn AS \"Allow connections\"",
        );
    }
    sql.push_str(", d.datacl AS \"Access privileges\"");
    sql.push_str(
        " FROM pg_catalog.pg_database d \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = d.datdba ORDER BY 1;",
    );
    sql
}

/// `\d` with no name: every relation kind.
#[must_use]
pub fn all_relations(verbose: bool, system: bool) -> String {
    relations_query(
        "'r', 'p', 'v', 'm', 'S', 'f'",
        "CASE c.relkind::text \
         WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' \
         WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' \
         WHEN 'S' THEN 'sequence' WHEN 'f' THEN 'foreign table' \
         ELSE 'other' END",
        verbose,
        system,
    )
}

/// `\dt`, `\di`, `\ds`, `\dv` and `\dm`.
#[must_use]
pub fn list_relations(kind: RelationKind, verbose: bool, system: bool) -> String {
    if kind == RelationKind::Index {
        let mut sql = String::from(
            "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
             CASE c.relkind::text WHEN 'i' THEN 'index' \
             WHEN 'I' THEN 'partitioned index' END AS \"Type\", \
             r.rolname AS \"Owner\", t.relname AS \"Table\"",
        );
        if verbose {
            sql.push_str(", c.relpersistence AS \"Persistence\", c.reltuples AS \"Rows\"");
        }
        sql.push_str(
            " FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_authid r ON r.oid = c.relowner \
             LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
             LEFT JOIN pg_catalog.pg_class t ON t.oid = i.indrelid",
        );
        if !system {
            sql.push_str(
                " WHERE c.relkind::text IN ('i', 'I') \
                 AND n.nspname::text NOT IN ('pg_catalog', 'information_schema') \
                 AND n.nspname::text NOT LIKE 'pg_toast%' ORDER BY 1, 2;",
            );
        } else {
            sql.push_str(
                " WHERE c.relkind::text IN ('i', 'I') \
                 AND n.nspname::text NOT LIKE 'pg_toast%' ORDER BY 1, 2;",
            );
        }
        return sql;
    }
    let type_expression = match kind {
        RelationKind::Table => {
            "CASE c.relkind::text WHEN 'r' THEN 'table' \
             WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' END"
        }
        RelationKind::Index => unreachable!("indexes use the dedicated query"),
        RelationKind::Sequence => "'sequence'",
        RelationKind::View => "'view'",
        RelationKind::MaterializedView => "'materialized view'",
    };
    relations_query(kind.relkinds(), type_expression, verbose, system)
}

fn relations_query(kinds: &str, type_expression: &str, verbose: bool, system: bool) -> String {
    let mut sql = format!(
        "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
         {type_expression} AS \"Type\", r.rolname AS \"Owner\""
    );
    if verbose {
        sql.push_str(", c.relpersistence AS \"Persistence\", c.reltuples AS \"Rows\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = c.relowner",
    );
    let visibility = if system {
        String::new()
    } else {
        " AND n.nspname::text NOT IN ('pg_catalog', 'information_schema')".to_owned()
    };
    sql.push_str(&format!(
        " WHERE c.relkind::text IN ({kinds}){visibility} \
         AND n.nspname::text NOT LIKE 'pg_toast%' ORDER BY 1, 2;"
    ));
    sql
}

/// Existence check used before `describe_columns`.
#[must_use]
pub fn describe_check(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT c.oid FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Column listing for `\d name` and `\d+ name`.
#[must_use]
pub fn describe_columns(schema: Option<&str>, relation: &str, verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT a.attname AS \"Column\", \
         CASE t.typname::text WHEN 'int4' THEN 'integer' WHEN 'int8' THEN 'bigint' \
         WHEN 'int2' THEN 'smallint' WHEN 'bool' THEN 'boolean' \
         WHEN 'float4' THEN 'real' WHEN 'float8' THEN 'double precision' \
         WHEN 'varchar' THEN 'character varying' WHEN 'bpchar' THEN 'character' \
         WHEN 'timestamptz' THEN 'timestamp with time zone' \
         WHEN 'timestamp' THEN 'timestamp without time zone' \
         WHEN 'timetz' THEN 'time with time zone' \
         WHEN 'time' THEN 'time without time zone' \
         ELSE t.typname::text END AS \"Type\", \
         CASE WHEN a.attnotnull THEN 'not null' ELSE '' END AS \"Nullable\", \
         a.atthasdef AS \"Has default\"",
    );
    if verbose {
        sql.push_str(", a.attnum AS \"Position\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_attribute a \
         LEFT JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_type t ON t.oid = a.atttypid",
    );
    sql.push_str(&format!(
        " WHERE c.relname::text = {}{} AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum;",
        quote_literal(relation),
        schema_filter(schema)
    ));
    sql
}

fn schema_filter(schema: Option<&str>) -> String {
    schema
        .map(|schema| format!(" AND n.nspname::text = {}", quote_literal(schema)))
        .unwrap_or_default()
}

/// `\dn` and `\dn+`.
#[must_use]
pub fn list_schemas(verbose: bool) -> String {
    let mut sql = String::from("SELECT n.nspname AS \"Name\", r.rolname AS \"Owner\"");
    if verbose {
        sql.push_str(", n.nspacl AS \"Access privileges\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_namespace n \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = n.nspowner \
         WHERE n.nspname::text NOT LIKE 'pg_%' AND n.nspname::text <> 'information_schema' \
         ORDER BY 1;",
    );
    sql
}

/// `\du` and `\du+`.
#[must_use]
pub fn list_roles(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT r.rolname AS \"Role name\", r.rolsuper AS \"Superuser\", \
         r.rolinherit AS \"Inherit\", r.rolcreaterole AS \"Create role\", \
         r.rolcreatedb AS \"Create DB\", r.rolcanlogin AS \"Login\", \
         r.rolconnlimit AS \"Conn limit\", r.rolvaliduntil AS \"Valid until\"",
    );
    if verbose {
        sql.push_str(", r.rolreplication AS \"Replication\", r.rolbypassrls AS \"Bypass RLS\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_authid r \
         WHERE r.rolname::text NOT LIKE 'pg_%' ORDER BY 1;",
    );
    sql
}

/// `\df` and `\df+`: function list with argument types when the server
/// provides `pg_get_function_arguments` (fallback for Rusty PostgreSQL).
#[must_use]
pub fn list_functions(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT n.nspname AS \"Schema\", p.proname AS \"Name\", \
         pg_catalog.format_type(p.prorettype, NULL) AS \"Result data type\", \
         p.proargtypes::text AS \"Argument data types\", \
         CASE p.prokind::text WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' \
         WHEN 'p' THEN 'proc' ELSE 'func' END AS \"Type\"",
    );
    if verbose {
        sql.push_str(
            ", p.prosrc AS \"Source\", p.provolatile AS \"Volatility\", \
             p.prosecdef AS \"Security definer\", p.proacl AS \"Access privileges\"",
        );
    }
    sql.push_str(
        " FROM pg_catalog.pg_proc p \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname::text NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2;",
    );
    sql
}

/// Stock PostgreSQL `\df` query, with human-readable argument types.
#[must_use]
pub fn list_functions_postgres(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT n.nspname AS \"Schema\", p.proname AS \"Name\", \
         pg_catalog.format_type(p.prorettype, NULL) AS \"Result data type\", \
         pg_catalog.pg_get_function_arguments(p.oid) AS \"Argument data types\", \
         CASE p.prokind::text WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' \
         WHEN 'p' THEN 'proc' ELSE 'func' END AS \"Type\"",
    );
    if verbose {
        sql.push_str(
            ", p.prosrc AS \"Source\", p.provolatile AS \"Volatility\", \
             p.prosecdef AS \"Security definer\", p.proacl AS \"Access privileges\"",
        );
    }
    sql.push_str(
        " FROM pg_catalog.pg_proc p \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname::text NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2;",
    );
    sql
}

/// `\dx` and `\dx+`.
#[must_use]
pub fn list_extensions(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT e.extname AS \"Name\", e.extversion AS \"Version\", \
         n.nspname AS \"Schema\"",
    );
    if verbose {
        sql.push_str(", e.extrelocatable AS \"Relocatable\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_extension e \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace ORDER BY 1;",
    );
    sql
}

/// `\dp` and `\z`.
#[must_use]
pub fn list_privileges() -> String {
    String::from(
        "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
         CASE c.relkind WHEN 'r' THEN 'table' WHEN 'v' THEN 'view' \
         WHEN 'm' THEN 'materialized view' WHEN 'S' THEN 'sequence' \
         WHEN 'f' THEN 'foreign table' ELSE 'other' END AS \"Type\", \
         c.relacl AS \"Access privileges\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname::text NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2;",
    )
}

/// `\dd`.
#[must_use]
pub fn list_comments() -> String {
    String::from(
        "SELECT d.objoid AS \"Object ID\", d.classoid AS \"Class ID\", \
         d.objsubid AS \"Sub ID\", d.description AS \"Description\" \
         FROM pg_catalog.pg_description d ORDER BY 1, 2, 3;",
    )
}

/// `\dT` and `\dT+`.
#[must_use]
pub fn list_types(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT n.nspname AS \"Schema\", t.typname AS \"Name\", \
         r.rolname AS \"Owner\"",
    );
    if verbose {
        sql.push_str(", t.typtype AS \"Type\", t.typcategory AS \"Category\"");
    }
    sql.push_str(
        " FROM pg_catalog.pg_type t \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = t.typowner \
         WHERE n.nspname::text NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2;",
    );
    sql
}

/// `\dD` and `\dD+`: list domains.
#[must_use]
pub fn list_domains(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT n.nspname AS \"Schema\", t.typname AS \"Name\", \
         pg_catalog.format_type(t.typbasetype, t.typtypmod) AS \"Type\", \
         (SELECT c.collname FROM pg_catalog.pg_collation c, pg_catalog.pg_type bt \
          WHERE c.oid = t.typcollation AND bt.oid = t.typbasetype \
          AND t.typcollation <> bt.typcollation) AS \"Collation\", \
         CASE WHEN t.typnotnull THEN 'not null' END AS \"Nullable\", \
         t.typdefault AS \"Default\", \
         pg_catalog.array_to_string(ARRAY( \
           SELECT pg_catalog.pg_get_constraintdef(r.oid, true) \
           FROM pg_catalog.pg_constraint r WHERE t.oid = r.contypid), ' ') AS \"Check\"",
    );
    if verbose {
        sql.push_str(
            ", pg_catalog.array_to_string(t.typacl, E'\\n') AS \"Access privileges\", \
             pg_catalog.pg_get_userbyid(t.typowner) AS \"Owner\", \
             pg_catalog.col_description(t.oid, 0) AS \"Description\"",
        );
    }
    sql.push_str(
        " FROM pg_catalog.pg_type t \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typtype = 'd' \
         AND n.nspname::text NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2;",
    );
    sql
}

/// One extra section shown by `\d name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailQuery {
    /// Section heading.
    pub title: String,
    /// SQL to run.
    pub sql: String,
    /// Whether a server error should be ignored (the catalog object may not
    /// exist on every server).
    pub optional: bool,
    /// SQL to try when the primary query fails on a server that lacks a
    /// catalog function.
    pub fallback: Option<String>,
}

fn detail(title: &str, sql: String, optional: bool) -> DetailQuery {
    DetailQuery {
        title: title.to_owned(),
        sql,
        optional,
        fallback: None,
    }
}

fn detail_with_fallback(title: &str, sql: String, fallback: String) -> DetailQuery {
    DetailQuery {
        title: title.to_owned(),
        sql,
        optional: true,
        fallback: Some(fallback),
    }
}

/// Kind lookup for `\d name`: returns OID, relation kind, schema and name.
#[must_use]
pub fn describe_kind(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT c.oid, c.relkind::text AS \"Kind\", n.nspname AS \"Schema\", \
         c.relname AS \"Name\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{} ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Indexes on a relation.
#[must_use]
pub fn describe_indexes(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT i.relname AS \"Name\", idx.indisunique AS \"Unique\", \
         idx.indisprimary AS \"Primary\" \
         FROM pg_catalog.pg_index idx \
         JOIN pg_catalog.pg_class i ON i.oid = idx.indexrelid \
         JOIN pg_catalog.pg_class t ON t.oid = idx.indrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         WHERE t.relname::text = {}{} ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Constraints on a relation.
#[must_use]
pub fn describe_constraints(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT con.conname AS \"Name\", con.contype::text AS \"Type\" \
         FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{} ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Triggers on a relation.
#[must_use]
pub fn describe_triggers(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT t.tgname AS \"Name\", p.proname AS \"Function\" \
         FROM pg_catalog.pg_trigger t \
         JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         WHERE c.relname::text = {}{} AND NOT t.tgisinternal ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Comments attached to a relation or its columns.
#[must_use]
pub fn describe_comments(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT CASE WHEN d.objsubid = 0 THEN '' ELSE a.attname END AS \"Column\", \
         d.description AS \"Description\" \
         FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         JOIN pg_catalog.pg_class cls ON cls.oid = d.classoid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = d.objoid \
         AND a.attnum = d.objsubid \
         WHERE c.relname::text = {}{} AND cls.relname::text = 'pg_class' ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Column defaults from `pg_attrdef`.
#[must_use]
pub fn describe_column_defaults(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT a.attname AS \"Column\", \
         pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS \"Default\" \
         FROM pg_catalog.pg_attrdef d \
         JOIN pg_catalog.pg_class c ON c.oid = d.adrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = d.adrelid \
         AND a.attnum = d.adnum \
         WHERE c.relname::text = {}{} ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Column defaults using the stored `pg_attrdef.adbin` text, for servers
/// without `pg_get_expr`.
#[must_use]
pub fn describe_column_defaults_fallback(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT a.attname AS \"Column\", d.adbin::text AS \"Default\" \
         FROM pg_catalog.pg_attrdef d \
         JOIN pg_catalog.pg_class c ON c.oid = d.adrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = d.adrelid \
         AND a.attnum = d.adnum \
         WHERE c.relname::text = {}{} ORDER BY 1;",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// View definition through `pg_get_viewdef`.
#[must_use]
pub fn describe_view_definition(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_get_viewdef(c.oid) AS \"Definition\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Sequence parameters from `pg_sequence`.
#[must_use]
pub fn describe_sequence_parameters(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT s.seqstart AS \"Start\", s.seqincrement AS \"Increment\", \
         s.seqmax AS \"Max\", s.seqmin AS \"Min\", s.seqcache AS \"Cache\", \
         s.seqcycle AS \"Cycle\" \
         FROM pg_catalog.pg_sequence s \
         JOIN pg_catalog.pg_class c ON c.oid = s.seqrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Current sequence value, read from the sequence relation itself.
#[must_use]
pub fn describe_sequence_value(schema: Option<&str>, relation: &str) -> String {
    let schema = schema.unwrap_or("public");
    format!(
        "SELECT last_value AS \"Last value\", is_called AS \"Is called\" FROM {}.{};",
        quote_identifier(schema),
        quote_identifier(relation)
    )
}

/// Index metadata from `pg_index`.
#[must_use]
pub fn describe_index_info(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT i.relname AS \"Index\", t.relname AS \"Table\", \
         idx.indisunique AS \"Unique\", idx.indisprimary AS \"Primary\" \
         FROM pg_catalog.pg_index idx \
         JOIN pg_catalog.pg_class i ON i.oid = idx.indexrelid \
         JOIN pg_catalog.pg_class t ON t.oid = idx.indrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace \
         WHERE i.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Index definition through `pg_get_indexdef`.
#[must_use]
pub fn describe_index_definition(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_get_indexdef(c.oid) AS \"Definition\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// Foreign server and options for a foreign table.
#[must_use]
pub fn describe_foreign_server(schema: Option<&str>, relation: &str) -> String {
    format!(
        "SELECT s.srvname AS \"Server\", f.ftoptions AS \"Options\" \
         FROM pg_catalog.pg_foreign_table f \
         JOIN pg_catalog.pg_class c ON c.oid = f.ftrelid \
         LEFT JOIN pg_catalog.pg_foreign_server s ON s.oid = f.ftserver \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = {}{};",
        quote_literal(relation),
        schema_filter(schema)
    )
}

/// The extra sections for `\d name`, chosen by the relation kind.
#[must_use]
pub fn describe_details(kind: &str, schema: Option<&str>, relation: &str) -> Vec<DetailQuery> {
    match kind {
        "r" | "p" => vec![
            detail("Indexes", describe_indexes(schema, relation), false),
            detail("Constraints", describe_constraints(schema, relation), false),
            detail("Triggers", describe_triggers(schema, relation), false),
            detail("Comments", describe_comments(schema, relation), false),
            detail_with_fallback(
                "Column defaults",
                describe_column_defaults(schema, relation),
                describe_column_defaults_fallback(schema, relation),
            ),
        ],
        "v" => vec![
            detail("Comments", describe_comments(schema, relation), false),
            detail(
                "View definition",
                describe_view_definition(schema, relation),
                true,
            ),
        ],
        "m" => vec![
            detail("Indexes", describe_indexes(schema, relation), false),
            detail("Comments", describe_comments(schema, relation), false),
        ],
        "S" => vec![
            detail(
                "Sequence parameters",
                describe_sequence_parameters(schema, relation),
                true,
            ),
            detail(
                "Current value",
                describe_sequence_value(schema, relation),
                false,
            ),
            detail("Comments", describe_comments(schema, relation), false),
        ],
        "i" | "I" => vec![
            detail("Index", describe_index_info(schema, relation), false),
            detail(
                "Index definition",
                describe_index_definition(schema, relation),
                true,
            ),
        ],
        "f" => vec![
            detail(
                "Foreign server",
                describe_foreign_server(schema, relation),
                true,
            ),
            detail("Comments", describe_comments(schema, relation), false),
        ],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_sql() {
        assert_eq!(
            list_databases(false),
            "SELECT d.datname AS \"Name\", r.rolname AS \"Owner\", \
             CASE d.encoding WHEN 0 THEN 'SQL_ASCII' WHEN 1 THEN 'EUC_JP' \
             WHEN 2 THEN 'EUC_CN' WHEN 3 THEN 'EUC_KR' WHEN 4 THEN 'EUC_TW' \
             WHEN 5 THEN 'EUC_JIS_2004' WHEN 6 THEN 'UTF8' WHEN 7 THEN 'MULE_INTERNAL' \
             WHEN 8 THEN 'LATIN1' WHEN 9 THEN 'LATIN2' WHEN 10 THEN 'LATIN3' \
             WHEN 11 THEN 'LATIN4' WHEN 12 THEN 'LATIN5' WHEN 13 THEN 'LATIN6' \
             WHEN 14 THEN 'LATIN7' WHEN 15 THEN 'LATIN8' WHEN 16 THEN 'LATIN9' \
             WHEN 17 THEN 'LATIN10' WHEN 18 THEN 'WIN1256' WHEN 19 THEN 'WIN1258' \
             WHEN 20 THEN 'WIN866' WHEN 21 THEN 'WIN874' WHEN 22 THEN 'KOI8R' \
             WHEN 23 THEN 'WIN1251' WHEN 24 THEN 'WIN1252' WHEN 25 THEN 'ISO_8859_5' \
             WHEN 26 THEN 'ISO_8859_6' WHEN 27 THEN 'ISO_8859_7' WHEN 28 THEN 'ISO_8859_8' \
             WHEN 29 THEN 'WIN1250' WHEN 30 THEN 'WIN1253' WHEN 31 THEN 'WIN1254' \
             WHEN 32 THEN 'WIN1255' WHEN 33 THEN 'WIN1257' WHEN 34 THEN 'KOI8U' \
             WHEN 35 THEN 'SJIS' WHEN 36 THEN 'BIG5' WHEN 37 THEN 'GBK' \
             WHEN 38 THEN 'UHC' WHEN 39 THEN 'GB18030' WHEN 40 THEN 'JOHAB' \
             ELSE 'UTF8' END AS \"Encoding\", \
             d.datcollate AS \"Collate\", d.datctype AS \"Ctype\", \
             d.datacl AS \"Access privileges\" \
             FROM pg_catalog.pg_database d \
             LEFT JOIN pg_catalog.pg_authid r ON r.oid = d.datdba ORDER BY 1;"
        );
    }

    #[test]
    fn tables_sql() {
        assert_eq!(
            list_relations(RelationKind::Table, false, false),
            "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
             CASE c.relkind::text WHEN 'r' THEN 'table' \
             WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' END AS \"Type\", \
             r.rolname AS \"Owner\" \
             FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_authid r ON r.oid = c.relowner \
             WHERE c.relkind::text IN ('r', 'p', 'f') \
             AND n.nspname::text NOT IN ('pg_catalog', 'information_schema') \
             AND n.nspname::text NOT LIKE 'pg_toast%' ORDER BY 1, 2;"
        );
    }

    #[test]
    fn relation_kinds_select_the_right_codes() {
        assert_eq!(RelationKind::Table.relkinds(), "'r', 'p', 'f'");
        assert_eq!(RelationKind::Index.relkinds(), "'i', 'I'");
        assert_eq!(RelationKind::Sequence.relkinds(), "'S'");
        assert_eq!(RelationKind::View.relkinds(), "'v'");
        assert_eq!(RelationKind::MaterializedView.relkinds(), "'m'");
    }

    #[test]
    fn schemas_sql() {
        assert_eq!(
            list_schemas(false),
            "SELECT n.nspname AS \"Name\", r.rolname AS \"Owner\" \
             FROM pg_catalog.pg_namespace n \
             LEFT JOIN pg_catalog.pg_authid r ON r.oid = n.nspowner \
             WHERE n.nspname::text NOT LIKE 'pg_%' AND n.nspname::text <> 'information_schema' \
             ORDER BY 1;"
        );
        assert!(list_schemas(true).contains("n.nspacl AS \"Access privileges\""));
    }

    #[test]
    fn roles_sql_has_expected_columns() {
        let sql = list_roles(false);
        assert!(sql.starts_with("SELECT r.rolname AS \"Role name\""));
        assert!(sql.contains("r.rolsuper AS \"Superuser\""));
        assert!(sql.ends_with("WHERE r.rolname::text NOT LIKE 'pg_%' ORDER BY 1;"));
        assert!(list_roles(true).contains("r.rolbypassrls"));
    }

    #[test]
    fn functions_sql() {
        let sql = list_functions_postgres(false);
        assert!(sql.contains("AS \"Result data type\""));
        assert!(sql.contains("pg_get_function_arguments"));
        let fallback = list_functions(false);
        assert!(fallback.contains("p.proargtypes::text AS \"Argument data types\""));
        assert!(sql.contains("CASE p.prokind::text WHEN 'a' THEN 'agg'"));
        assert!(sql.ends_with("ORDER BY 1, 2;"));
        assert!(list_functions(true).contains("p.prosrc AS \"Source\""));
        assert!(list_functions(true).contains("p.proacl AS \"Access privileges\""));
    }

    #[test]
    fn extensions_privileges_comments_and_types() {
        assert!(list_extensions(false).contains("FROM pg_catalog.pg_extension e"));
        assert!(list_extensions(true).contains("e.extrelocatable"));
        assert!(list_privileges().contains("c.relacl AS \"Access privileges\""));
        assert!(list_comments().contains("FROM pg_catalog.pg_description d"));
        assert!(list_types(true).contains("t.typcategory AS \"Category\""));
        assert!(list_domains(false).contains("WHERE t.typtype = 'd'"));
        assert!(list_domains(false).contains("pg_catalog.format_type(t.typbasetype, t.typtypmod)"));
        assert!(list_domains(false).contains("AS \"Check\""));
        assert!(!list_domains(false).contains("AS \"Owner\""));
        assert!(list_domains(true).contains("AS \"Owner\""));
        assert!(list_domains(true).contains("AS \"Description\""));
    }

    #[test]
    fn quoting_helpers_escape_delimiters() {
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn describe_check_quotes_names() {
        assert_eq!(
            describe_check(None, "weird'name"),
            "SELECT c.oid FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname::text = 'weird''name';"
        );
        assert_eq!(
            describe_check(Some("public"), "t"),
            "SELECT c.oid FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname::text = 't' AND n.nspname::text = 'public';"
        );
    }

    #[test]
    fn describe_columns_sql() {
        let sql = describe_columns(Some("public"), "t", false);
        assert!(sql.starts_with("SELECT a.attname AS \"Column\""));
        assert!(sql.contains("WHEN 'int4' THEN 'integer'"));
        assert!(sql.contains("LEFT JOIN pg_catalog.pg_type t"));
        assert!(sql.ends_with(
            "WHERE c.relname::text = 't' AND n.nspname::text = 'public' \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum;"
        ));
        assert!(describe_columns(None, "t", true).contains("a.attnum AS \"Position\""));
    }

    #[test]
    fn catalog_query_maps_commands() {
        assert_eq!(
            catalog_query(&MetaCommand::ListDatabases { verbose: false }),
            Some(CatalogQuery::Single(list_databases(false)))
        );
        assert!(matches!(
            catalog_query(&MetaCommand::ListFunctions {
                verbose: false,
                pattern: None
            }),
            Some(CatalogQuery::Fallback { .. })
        ));
        assert!(matches!(
            catalog_query(&MetaCommand::Describe {
                verbose: false,
                system: false,
                name: Some("public.t".to_owned())
            }),
            Some(CatalogQuery::Describe { .. })
        ));
        assert!(matches!(
            catalog_query(&MetaCommand::Describe {
                verbose: false,
                system: false,
                name: None
            }),
            Some(CatalogQuery::Single(_))
        ));
        assert_eq!(catalog_query(&MetaCommand::Quit), None);
        assert_eq!(catalog_query(&MetaCommand::ConnectionInfo), None);
    }

    #[test]
    fn describe_kind_is_golden() {
        assert_eq!(
            describe_kind(Some("public"), "t"),
            "SELECT c.oid, c.relkind::text AS \"Kind\", n.nspname AS \"Schema\", \
             c.relname AS \"Name\" FROM pg_catalog.pg_class c \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname::text = 't' AND n.nspname::text = 'public' ORDER BY 1;"
        );
    }

    #[test]
    fn describe_indexes_is_golden() {
        assert_eq!(
            describe_indexes(None, "t"),
            "SELECT i.relname AS \"Name\", idx.indisunique AS \"Unique\", \
             idx.indisprimary AS \"Primary\" FROM pg_catalog.pg_index idx \
             JOIN pg_catalog.pg_class i ON i.oid = idx.indexrelid \
             JOIN pg_catalog.pg_class t ON t.oid = idx.indrelid \
             LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
             WHERE t.relname::text = 't' ORDER BY 1;"
        );
    }

    #[test]
    fn describe_constraints_and_triggers() {
        let constraints = describe_constraints(Some("s"), "t");
        assert!(constraints.contains("con.conname AS \"Name\""));
        assert!(constraints.contains("con.contype::text AS \"Type\""));
        assert!(constraints.contains("WHERE c.relname::text = 't' AND n.nspname::text = 's'"));
        let triggers = describe_triggers(None, "t");
        assert!(triggers.contains("t.tgname AS \"Name\""));
        assert!(triggers.contains("p.proname AS \"Function\""));
        assert!(triggers.contains("AND NOT t.tgisinternal"));
    }

    #[test]
    fn describe_comments_and_defaults() {
        let comments = describe_comments(None, "t");
        assert!(comments.contains("d.description AS \"Description\""));
        assert!(comments.contains("cls.relname::text = 'pg_class'"));
        let defaults = describe_column_defaults(None, "t");
        assert!(defaults.contains("pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS \"Default\""));
        assert!(defaults.contains("FROM pg_catalog.pg_attrdef d"));
    }

    #[test]
    fn sequence_sql_quotes_names() {
        assert_eq!(
            describe_sequence_value(Some("public"), "my seq"),
            "SELECT last_value AS \"Last value\", is_called AS \"Is called\" \
             FROM \"public\".\"my seq\";"
        );
        assert!(describe_sequence_parameters(None, "s").contains("pg_catalog.pg_sequence"));
        assert_eq!(
            describe_sequence_value(None, "s"),
            "SELECT last_value AS \"Last value\", is_called AS \"Is called\" \
             FROM \"public\".\"s\";"
        );
    }

    #[test]
    fn index_and_foreign_table_sql() {
        let index = describe_index_info(None, "idx");
        assert!(index.contains("idx.indisunique AS \"Unique\""));
        assert!(index.contains("WHERE i.relname::text = 'idx'"));
        assert!(describe_index_definition(None, "idx").contains("pg_get_indexdef"));
        let foreign = describe_foreign_server(None, "ft");
        assert!(foreign.contains("f.ftoptions AS \"Options\""));
        assert!(foreign.contains("pg_catalog.pg_foreign_table f"));
    }

    #[test]
    fn view_definition_sql() {
        assert!(describe_view_definition(None, "v").contains("pg_get_viewdef"));
    }

    #[test]
    fn describe_details_selects_sections_by_kind() {
        let titles = |kind: &str| -> Vec<String> {
            describe_details(kind, None, "t")
                .into_iter()
                .map(|query| query.title)
                .collect()
        };
        assert_eq!(
            titles("r"),
            vec![
                "Indexes",
                "Constraints",
                "Triggers",
                "Comments",
                "Column defaults"
            ]
        );
        assert_eq!(titles("v"), vec!["Comments", "View definition"]);
        assert_eq!(titles("m"), vec!["Indexes", "Comments"]);
        assert_eq!(
            titles("S"),
            vec!["Sequence parameters", "Current value", "Comments"]
        );
        assert_eq!(titles("i"), vec!["Index", "Index definition"]);
        assert_eq!(titles("f"), vec!["Foreign server", "Comments"]);
        assert!(titles("c").is_empty());
    }

    #[test]
    fn every_catalog_command_maps_to_sql() {
        let commands = [
            MetaCommand::ListDatabases { verbose: true },
            MetaCommand::ListRelations {
                kind: RelationKind::Index,
                verbose: false,
                system: false,
                pattern: Some("x".to_owned()),
            },
            MetaCommand::ListSchemas {
                verbose: false,
                pattern: None,
            },
            MetaCommand::ListRoles {
                verbose: false,
                pattern: None,
            },
            MetaCommand::ListFunctions {
                verbose: false,
                pattern: None,
            },
            MetaCommand::ListExtensions {
                verbose: false,
                pattern: None,
            },
            MetaCommand::ListPrivileges { pattern: None },
            MetaCommand::ListComments { pattern: None },
            MetaCommand::ListTypes {
                verbose: false,
                pattern: None,
            },
        ];
        for command in commands {
            assert!(catalog_query(&command).is_some(), "{command:?}");
        }
    }
}
