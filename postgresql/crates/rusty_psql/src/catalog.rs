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
        /// Query returning the relation OID when the relation exists.
        check: String,
        /// Query describing the columns.
        columns: String,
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
                check: describe_check(schema.as_deref(), &relation),
                columns: describe_columns(schema.as_deref(), &relation, *verbose),
            });
        }
        MetaCommand::ListSchemas { verbose, .. } => list_schemas(*verbose),
        MetaCommand::ListRoles { verbose, .. } => list_roles(*verbose),
        MetaCommand::ListFunctions { verbose, .. } => list_functions(*verbose),
        MetaCommand::ListExtensions { verbose, .. } => list_extensions(*verbose),
        MetaCommand::ListPrivileges { .. } => list_privileges(),
        MetaCommand::ListComments { .. } => list_comments(),
        MetaCommand::ListTypes { verbose, .. } => list_types(*verbose),
        _ => return None,
    };
    Some(CatalogQuery::Single(single))
}

/// Quotes `value` as a SQL string literal.
#[must_use]
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `\l` and `\l+`.
#[must_use]
pub fn list_databases(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT d.datname AS \"Name\", r.rolname AS \"Owner\", \
         d.encoding AS \"Encoding\", \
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
        "'r', 'p', 'v', 'm', 'S', 'f', 'i', 'I'",
        "CASE c.relkind::text \
         WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' \
         WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' \
         WHEN 'S' THEN 'sequence' WHEN 'f' THEN 'foreign table' \
         WHEN 'i' THEN 'index' WHEN 'I' THEN 'partitioned index' \
         ELSE 'other' END",
        verbose,
        system,
    )
}

/// `\dt`, `\di`, `\ds`, `\dv` and `\dm`.
#[must_use]
pub fn list_relations(kind: RelationKind, verbose: bool, system: bool) -> String {
    let type_expression = match kind {
        RelationKind::Table => {
            "CASE c.relkind::text WHEN 'r' THEN 'table' \
             WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' END"
        }
        RelationKind::Index => {
            "CASE c.relkind::text WHEN 'i' THEN 'index' WHEN 'I' THEN 'partitioned index' END"
        }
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
         t.typname AS \"Type\", \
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
    sql.push_str(" FROM pg_catalog.pg_authid r ORDER BY 1;");
    sql
}

/// `\df` and `\df+`.
#[must_use]
pub fn list_functions(verbose: bool) -> String {
    let mut sql = String::from(
        "SELECT n.nspname AS \"Schema\", p.proname AS \"Name\", \
         t.typname AS \"Result type\", p.pronargs AS \"Arguments\", \
         CASE p.prokind::text WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' \
         WHEN 'p' THEN 'proc' ELSE 'func' END AS \"Type\"",
    );
    if verbose {
        sql.push_str(
            ", p.provolatile AS \"Volatility\", p.prosecdef AS \"Security definer\", \
             p.proacl AS \"Access privileges\"",
        );
    }
    sql.push_str(
        " FROM pg_catalog.pg_proc p \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         LEFT JOIN pg_catalog.pg_type t ON t.oid = p.prorettype \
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_sql() {
        assert_eq!(
            list_databases(false),
            "SELECT d.datname AS \"Name\", r.rolname AS \"Owner\", \
             d.encoding AS \"Encoding\", \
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
        assert!(sql.ends_with("FROM pg_catalog.pg_authid r ORDER BY 1;"));
        assert!(list_roles(true).contains("r.rolbypassrls"));
    }

    #[test]
    fn functions_sql() {
        let sql = list_functions(false);
        assert!(sql.contains("t.typname AS \"Result type\""));
        assert!(sql.contains("CASE p.prokind::text WHEN 'a' THEN 'agg'"));
        assert!(sql.ends_with("ORDER BY 1, 2;"));
    }

    #[test]
    fn extensions_privileges_comments_and_types() {
        assert!(list_extensions(false).contains("FROM pg_catalog.pg_extension e"));
        assert!(list_extensions(true).contains("e.extrelocatable"));
        assert!(list_privileges().contains("c.relacl AS \"Access privileges\""));
        assert!(list_comments().contains("FROM pg_catalog.pg_description d"));
        assert!(list_types(true).contains("t.typcategory AS \"Category\""));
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
        assert!(sql.contains("t.typname AS \"Type\""));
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
