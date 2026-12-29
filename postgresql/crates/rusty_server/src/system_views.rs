//! Virtual `pg_catalog` views exposing commonly queried catalog metadata.
//!
//! The views are registered as read-only system relations in the catalog so
//! they can be resolved, planned and joined like ordinary relations. Their rows
//! are generated from the live catalog and DDL state at scan time.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, Catalog, CatalogError, ColumnStatistics,
    FIRST_NORMAL_OBJECT_ID, Oid, PG_CATALOG_NAMESPACE, PG_PROC_RELATION, PG_STATISTIC_RELATION,
    Persistence, RelKind, Relation, RelationOptions,
};
use rusty_types::Datum;
use rusty_types::catalog::{RegProc, RegType, Xid};
use rusty_types::datetime::{Interval, TimestampTz};
use rusty_types::oid;

use crate::ddl::DdlState;
use crate::guc::{GUC_DEFINITIONS, GucMap, definition as guc_definition};

const PG_TABLES_OID: u32 = 13_400;
const PG_VIEWS_OID: u32 = 13_401;
const PG_MATVIEWS_OID: u32 = 13_402;
const PG_INDEXES_OID: u32 = 13_403;
const PG_ROLES_OID: u32 = 13_404;
const PG_SETTINGS_OID: u32 = 13_405;
const PG_SEQUENCES_OID: u32 = 13_406;
const PG_OPERATOR_OID: u32 = 13_407;
const PG_OPCLASS_OID: u32 = 13_408;
const PG_CAST_OID: u32 = 13_409;
const PG_POLICIES_OID: u32 = 13_410;
const PG_STATS_OID: u32 = 13_411;
const PG_PREPARED_XACTS_OID: u32 = 13_412;
const PG_AVAILABLE_EXTENSIONS_OID: u32 = 13_413;
const PG_EVENT_TRIGGER_OID: u32 = 13_414;
const PG_CONFIG_OID: u32 = 13_420;
const PG_PREPARED_STATEMENTS_OID: u32 = 13_421;
const PG_TIMEZONE_NAMES_OID: u32 = 13_422;
const PG_TIMEZONE_ABBREVS_OID: u32 = 13_423;
const PG_CURSORS_OID: u32 = 13_424;
const PG_HBA_FILE_RULES_OID: u32 = 13_425;
const PG_IDENT_FILE_MAPPINGS_OID: u32 = 13_426;
const PG_REPLICATION_SLOTS_OID: u32 = 13_427;
const PG_PUBLICATION_TABLES_OID: u32 = 13_428;
const PG_TS_CONFIG_OID: u32 = 13_429;
const PG_REPLICATION_ORIGIN_OID: u32 = 13_430;
const PG_REPLICATION_ORIGIN_STATUS_OID: u32 = 13_431;

/// One column of a virtual catalog view.
struct ViewColumn {
    name: &'static str,
    type_oid: u32,
}

/// A virtual catalog view backed by generated rows.
struct ViewRelation {
    oid: u32,
    name: &'static str,
    columns: &'static [ViewColumn],
}

const fn column(name: &'static str, type_oid: u32) -> ViewColumn {
    ViewColumn { name, type_oid }
}

const PG_TABLES_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("tablename", oid::OID_NAME),
    column("tableowner", oid::OID_NAME),
    column("tablespace", oid::OID_NAME),
    column("hasindexes", oid::OID_BOOL),
    column("hasrules", oid::OID_BOOL),
    column("hastriggers", oid::OID_BOOL),
    column("rowsecurity", oid::OID_BOOL),
];

const PG_VIEWS_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("viewname", oid::OID_NAME),
    column("viewowner", oid::OID_NAME),
    column("definition", oid::OID_TEXT),
];

const PG_MATVIEWS_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("matviewname", oid::OID_NAME),
    column("matviewowner", oid::OID_NAME),
    column("tablespace", oid::OID_NAME),
    column("hasindexes", oid::OID_BOOL),
    column("ispopulated", oid::OID_BOOL),
    column("definition", oid::OID_TEXT),
];

const PG_INDEXES_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("tablename", oid::OID_NAME),
    column("indexname", oid::OID_NAME),
    column("tablespace", oid::OID_NAME),
    column("indexdef", oid::OID_TEXT),
];

const PG_ROLES_COLUMNS: &[ViewColumn] = &[
    column("rolname", oid::OID_NAME),
    column("rolsuper", oid::OID_BOOL),
    column("rolinherit", oid::OID_BOOL),
    column("rolcreaterole", oid::OID_BOOL),
    column("rolcreatedb", oid::OID_BOOL),
    column("rolcanlogin", oid::OID_BOOL),
    column("rolreplication", oid::OID_BOOL),
    column("rolbypassrls", oid::OID_BOOL),
    column("rolconnlimit", oid::OID_INT4),
    column("rolpassword", oid::OID_TEXT),
    column("rolvaliduntil", oid::OID_TIMESTAMPTZ),
    column("rolconfig", oid::OID_TEXT_ARRAY),
    column("oid", oid::OID_OID),
];

const PG_SETTINGS_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_TEXT),
    column("setting", oid::OID_TEXT),
    column("unit", oid::OID_TEXT),
    column("category", oid::OID_TEXT),
    column("short_desc", oid::OID_TEXT),
    column("extra_desc", oid::OID_TEXT),
    column("context", oid::OID_TEXT),
    column("vartype", oid::OID_TEXT),
    column("source", oid::OID_TEXT),
    column("min_val", oid::OID_TEXT),
    column("max_val", oid::OID_TEXT),
    column("enumvals", oid::OID_TEXT_ARRAY),
    column("boot_val", oid::OID_TEXT),
    column("reset_val", oid::OID_TEXT),
    column("sourcefile", oid::OID_TEXT),
    column("sourceline", oid::OID_INT4),
    column("pending_restart", oid::OID_BOOL),
];

const PG_SEQUENCES_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("sequencename", oid::OID_NAME),
    column("sequenceowner", oid::OID_NAME),
    column("data_type", oid::OID_REGTYPE),
    column("start_value", oid::OID_INT8),
    column("min_value", oid::OID_INT8),
    column("max_value", oid::OID_INT8),
    column("increment_by", oid::OID_INT8),
    column("cycle", oid::OID_BOOL),
    column("cache_size", oid::OID_INT8),
    column("last_value", oid::OID_INT8),
];

const PG_OPERATOR_COLUMNS: &[ViewColumn] = &[
    column("oid", oid::OID_OID),
    column("oprname", oid::OID_NAME),
    column("oprnamespace", oid::OID_OID),
    column("oprowner", oid::OID_OID),
    column("oprkind", oid::OID_CHAR),
    column("oprcanmerge", oid::OID_BOOL),
    column("oprcanhash", oid::OID_BOOL),
    column("oprleft", oid::OID_OID),
    column("oprright", oid::OID_OID),
    column("oprresult", oid::OID_OID),
    column("oprcom", oid::OID_OID),
    column("oprnegate", oid::OID_OID),
    column("oprcode", oid::OID_REGPROC),
    column("oprrest", oid::OID_REGPROC),
    column("oprjoin", oid::OID_REGPROC),
];

const PG_OPCLASS_COLUMNS: &[ViewColumn] = &[
    column("oid", oid::OID_OID),
    column("opcmethod", oid::OID_OID),
    column("opcname", oid::OID_NAME),
    column("opcnamespace", oid::OID_OID),
    column("opcowner", oid::OID_OID),
    column("opcfamily", oid::OID_OID),
    column("opcintype", oid::OID_OID),
    column("opcdefault", oid::OID_BOOL),
    column("opckeytype", oid::OID_OID),
];

const PG_CAST_COLUMNS: &[ViewColumn] = &[
    column("oid", oid::OID_OID),
    column("castsource", oid::OID_OID),
    column("casttarget", oid::OID_OID),
    column("castfunc", oid::OID_OID),
    column("castcontext", oid::OID_CHAR),
    column("castmethod", oid::OID_CHAR),
];

const PG_POLICIES_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("tablename", oid::OID_NAME),
    column("policyname", oid::OID_NAME),
    column("permissive", oid::OID_TEXT),
    column("roles", oid::OID_NAME_ARRAY),
    column("cmd", oid::OID_TEXT),
    column("qual", oid::OID_TEXT),
    column("with_check", oid::OID_TEXT),
];

const PG_STATS_COLUMNS: &[ViewColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("tablename", oid::OID_NAME),
    column("attname", oid::OID_NAME),
    column("inherited", oid::OID_BOOL),
    column("null_frac", oid::OID_FLOAT4),
    column("avg_width", oid::OID_INT4),
    column("n_distinct", oid::OID_FLOAT4),
    column("most_common_vals", oid::OID_TEXT),
    column("most_common_freqs", oid::OID_TEXT),
    column("histogram_bounds", oid::OID_TEXT),
    column("correlation", oid::OID_FLOAT4),
    column("most_common_elems", oid::OID_TEXT),
    column("most_common_elem_freqs", oid::OID_TEXT),
    column("elem_count_histogram", oid::OID_TEXT),
];

const PG_PREPARED_XACTS_COLUMNS: &[ViewColumn] = &[
    column("transaction", oid::OID_XID),
    column("gid", oid::OID_TEXT),
    column("prepared", oid::OID_TIMESTAMPTZ),
    column("owner", oid::OID_NAME),
    column("database", oid::OID_NAME),
];

const PG_AVAILABLE_EXTENSIONS_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_NAME),
    column("default_version", oid::OID_TEXT),
    column("installed_version", oid::OID_TEXT),
    column("comment", oid::OID_TEXT),
];

const PG_EVENT_TRIGGER_COLUMNS: &[ViewColumn] = &[
    column("oid", oid::OID_OID),
    column("evtname", oid::OID_NAME),
    column("evtevent", oid::OID_NAME),
    column("evtowner", oid::OID_OID),
    column("evtfoid", oid::OID_OID),
    column("evtenabled", oid::OID_CHAR),
    column("evttags", oid::OID_TEXT_ARRAY),
];

const PG_CONFIG_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_TEXT),
    column("setting", oid::OID_TEXT),
];

const PG_PREPARED_STATEMENTS_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_TEXT),
    column("statement", oid::OID_TEXT),
    column("prepare_time", oid::OID_TIMESTAMPTZ),
    column("parameter_types", oid::OID_TEXT_ARRAY),
    column("result_types", oid::OID_TEXT_ARRAY),
    column("from_sql", oid::OID_BOOL),
    column("generic_plans", oid::OID_INT8),
    column("custom_plans", oid::OID_INT8),
];

const PG_TIMEZONE_NAMES_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_TEXT),
    column("abbrev", oid::OID_TEXT),
    column("utc_offset", oid::OID_INTERVAL),
    column("is_dst", oid::OID_BOOL),
];

const PG_TIMEZONE_ABBREVS_COLUMNS: &[ViewColumn] = &[
    column("abbrev", oid::OID_TEXT),
    column("utc_offset", oid::OID_INTERVAL),
    column("is_dst", oid::OID_BOOL),
];

const PG_CURSORS_COLUMNS: &[ViewColumn] = &[
    column("name", oid::OID_TEXT),
    column("statement", oid::OID_TEXT),
    column("is_holdable", oid::OID_BOOL),
    column("is_binary", oid::OID_BOOL),
    column("is_scrollable", oid::OID_BOOL),
    column("creation_time", oid::OID_TIMESTAMPTZ),
];

const PG_HBA_FILE_RULES_COLUMNS: &[ViewColumn] = &[
    column("rule_number", oid::OID_INT4),
    column("file_name", oid::OID_TEXT),
    column("line_number", oid::OID_INT4),
    column("type", oid::OID_TEXT),
    column("database", oid::OID_TEXT_ARRAY),
    column("user_name", oid::OID_TEXT_ARRAY),
    column("address", oid::OID_TEXT),
    column("netmask", oid::OID_TEXT),
    column("auth_method", oid::OID_TEXT),
    column("options", oid::OID_TEXT_ARRAY),
    column("error", oid::OID_TEXT),
];

const PG_IDENT_FILE_MAPPINGS_COLUMNS: &[ViewColumn] = &[
    column("map_number", oid::OID_INT4),
    column("file_name", oid::OID_TEXT),
    column("line_number", oid::OID_INT4),
    column("map_name", oid::OID_TEXT),
    column("sys_name", oid::OID_TEXT),
    column("pg_username", oid::OID_TEXT),
    column("error", oid::OID_TEXT),
];

const PG_REPLICATION_SLOTS_COLUMNS: &[ViewColumn] = &[
    column("slot_name", oid::OID_NAME),
    column("plugin", oid::OID_NAME),
    column("slot_type", oid::OID_TEXT),
    column("datoid", oid::OID_OID),
    column("database", oid::OID_NAME),
    column("temporary", oid::OID_BOOL),
    column("active", oid::OID_BOOL),
    column("active_pid", oid::OID_INT4),
    column("xmin", oid::OID_XID),
    column("catalog_xmin", oid::OID_XID),
    column("restart_lsn", oid::OID_PG_LSN),
    column("confirmed_flush_lsn", oid::OID_PG_LSN),
    column("wal_status", oid::OID_TEXT),
    column("safe_wal_size", oid::OID_INT8),
    column("two_phase", oid::OID_BOOL),
    column("conflicting", oid::OID_BOOL),
];

const PG_PUBLICATION_TABLES_COLUMNS: &[ViewColumn] = &[
    column("pubname", oid::OID_NAME),
    column("schemaname", oid::OID_NAME),
    column("tablename", oid::OID_NAME),
];

const PG_TS_CONFIG_COLUMNS: &[ViewColumn] = &[
    column("oid", oid::OID_OID),
    column("cfgname", oid::OID_NAME),
    column("cfgnamespace", oid::OID_OID),
    column("cfgowner", oid::OID_OID),
    column("cfgparser", oid::OID_OID),
];

const PG_REPLICATION_ORIGIN_COLUMNS: &[ViewColumn] = &[
    column("roident", oid::OID_OID),
    column("roname", oid::OID_TEXT),
];

const PG_REPLICATION_ORIGIN_STATUS_COLUMNS: &[ViewColumn] = &[
    column("local_id", oid::OID_OID),
    column("external_id", oid::OID_TEXT),
    column("remote_lsn", oid::OID_PG_LSN),
    column("local_lsn", oid::OID_PG_LSN),
];

/// PostgreSQL 18's complete set of operator names, used to pick operator
/// function definitions out of the built-in registry.
const PG18_OPERATOR_NAMES: &[&str] = &[
    "!!", "!~", "!~*", "!~~", "!~~*", "#", "##", "#-", "#>", "#>>", "%", "&", "&&", "&<",
    "&<|", "&>", "*", "*<", "*<=", "*<>", "*=", "*>", "*>=", "+", "-", "->", "->>", "-|-", "/",
    "<", "<->", "<<", "<<=", "<<|", "<=", "<>", "<@", "<^", "=", ">", ">=", ">>", ">>=", ">^",
    "?", "?#", "?&", "?-", "?-|", "?|", "?||", "@", "@-@", "@>", "@?", "@@", "@@@", "^", "^@", "|",
    "|&>", "|/", "|>>", "||", "||/", "~", "~*", "~<=~", "~<~", "~=", "~>=~", "~>~", "~~", "~~*",
];

const VIEW_RELATIONS: &[ViewRelation] = &[
    ViewRelation {
        oid: PG_TABLES_OID,
        name: "pg_tables",
        columns: PG_TABLES_COLUMNS,
    },
    ViewRelation {
        oid: PG_VIEWS_OID,
        name: "pg_views",
        columns: PG_VIEWS_COLUMNS,
    },
    ViewRelation {
        oid: PG_MATVIEWS_OID,
        name: "pg_matviews",
        columns: PG_MATVIEWS_COLUMNS,
    },
    ViewRelation {
        oid: PG_INDEXES_OID,
        name: "pg_indexes",
        columns: PG_INDEXES_COLUMNS,
    },
    ViewRelation {
        oid: PG_ROLES_OID,
        name: "pg_roles",
        columns: PG_ROLES_COLUMNS,
    },
    ViewRelation {
        oid: PG_SETTINGS_OID,
        name: "pg_settings",
        columns: PG_SETTINGS_COLUMNS,
    },
    ViewRelation {
        oid: PG_SEQUENCES_OID,
        name: "pg_sequences",
        columns: PG_SEQUENCES_COLUMNS,
    },
    ViewRelation {
        oid: PG_OPERATOR_OID,
        name: "pg_operator",
        columns: PG_OPERATOR_COLUMNS,
    },
    ViewRelation {
        oid: PG_OPCLASS_OID,
        name: "pg_opclass",
        columns: PG_OPCLASS_COLUMNS,
    },
    ViewRelation {
        oid: PG_CAST_OID,
        name: "pg_cast",
        columns: PG_CAST_COLUMNS,
    },
    ViewRelation {
        oid: PG_POLICIES_OID,
        name: "pg_policies",
        columns: PG_POLICIES_COLUMNS,
    },
    ViewRelation {
        oid: PG_STATS_OID,
        name: "pg_stats",
        columns: PG_STATS_COLUMNS,
    },
    ViewRelation {
        oid: PG_PREPARED_XACTS_OID,
        name: "pg_prepared_xacts",
        columns: PG_PREPARED_XACTS_COLUMNS,
    },
    ViewRelation {
        oid: PG_AVAILABLE_EXTENSIONS_OID,
        name: "pg_available_extensions",
        columns: PG_AVAILABLE_EXTENSIONS_COLUMNS,
    },
    ViewRelation {
        oid: PG_EVENT_TRIGGER_OID,
        name: "pg_event_trigger",
        columns: PG_EVENT_TRIGGER_COLUMNS,
    },
    ViewRelation {
        oid: PG_CONFIG_OID,
        name: "pg_config",
        columns: PG_CONFIG_COLUMNS,
    },
    ViewRelation {
        oid: PG_PREPARED_STATEMENTS_OID,
        name: "pg_prepared_statements",
        columns: PG_PREPARED_STATEMENTS_COLUMNS,
    },
    ViewRelation {
        oid: PG_TIMEZONE_NAMES_OID,
        name: "pg_timezone_names",
        columns: PG_TIMEZONE_NAMES_COLUMNS,
    },
    ViewRelation {
        oid: PG_TIMEZONE_ABBREVS_OID,
        name: "pg_timezone_abbrevs",
        columns: PG_TIMEZONE_ABBREVS_COLUMNS,
    },
    ViewRelation {
        oid: PG_CURSORS_OID,
        name: "pg_cursors",
        columns: PG_CURSORS_COLUMNS,
    },
    ViewRelation {
        oid: PG_HBA_FILE_RULES_OID,
        name: "pg_hba_file_rules",
        columns: PG_HBA_FILE_RULES_COLUMNS,
    },
    ViewRelation {
        oid: PG_IDENT_FILE_MAPPINGS_OID,
        name: "pg_ident_file_mappings",
        columns: PG_IDENT_FILE_MAPPINGS_COLUMNS,
    },
    ViewRelation {
        oid: PG_REPLICATION_SLOTS_OID,
        name: "pg_replication_slots",
        columns: PG_REPLICATION_SLOTS_COLUMNS,
    },
    ViewRelation {
        oid: PG_PUBLICATION_TABLES_OID,
        name: "pg_publication_tables",
        columns: PG_PUBLICATION_TABLES_COLUMNS,
    },
    ViewRelation {
        oid: PG_TS_CONFIG_OID,
        name: "pg_ts_config",
        columns: PG_TS_CONFIG_COLUMNS,
    },
    ViewRelation {
        oid: PG_REPLICATION_ORIGIN_OID,
        name: "pg_replication_origin",
        columns: PG_REPLICATION_ORIGIN_COLUMNS,
    },
    ViewRelation {
        oid: PG_REPLICATION_ORIGIN_STATUS_OID,
        name: "pg_replication_origin_status",
        columns: PG_REPLICATION_ORIGIN_STATUS_COLUMNS,
    },
];

/// Returns `true` when `oid` is one of the virtual `pg_catalog` views.
pub(crate) fn is_virtual_view(oid: Oid) -> bool {
    VIEW_RELATIONS.iter().any(|view| view.oid == oid.value())
}

/// Installs the virtual `pg_catalog` views into the catalog so they can be
/// resolved, planned and joined.
pub(crate) fn install(catalog: &mut Catalog) -> Result<(), CatalogError> {
    let namespace = catalog.namespace("pg_catalog")?.oid;
    for view in VIEW_RELATIONS {
        if catalog.relation_by_oid(Oid::new(view.oid)).is_ok() {
            continue;
        }
        let mut relation = Relation::new(
            Oid::new(view.oid),
            view.name,
            namespace,
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )?;
        relation.options = RelationOptions::heap();
        for (index, column) in view.columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).unwrap_or(i16::MAX);
            relation.add_attribute(Attribute::new(
                column.name,
                Oid::new(column.type_oid),
                attnum,
            )?)?;
        }
        catalog.add_relation(relation)?;
    }
    Ok(())
}

fn role_name(catalog: &Catalog, oid: Oid) -> String {
    catalog
        .role_by_oid(oid)
        .map(|role| role.name.clone())
        .unwrap_or_else(|_| oid.value().to_string())
}

fn schema_name(catalog: &Catalog, relation: &Relation) -> Option<String> {
    catalog
        .namespace_by_oid(relation.namespace)
        .ok()
        .map(|namespace| namespace.name.clone())
}

fn tablespace_datum(ddl: &DdlState, tablespace: Oid) -> Datum {
    match tablespace.value() {
        0 => Datum::Null,
        1663 => Datum::Text("pg_default".to_owned()),
        1664 => Datum::Text("pg_global".to_owned()),
        oid => ddl
            .tablespaces
            .get(&oid)
            .map(|meta| Datum::Text(meta.name.clone()))
            .unwrap_or(Datum::Null),
    }
}

fn has_indexes(catalog: &Catalog, relation: Oid) -> bool {
    catalog.indexes_on(relation).next().is_some()
}

fn has_triggers(ddl: &DdlState, relation: Oid) -> bool {
    ddl.triggers
        .values()
        .any(|trigger| trigger.relation == relation.value())
}

fn is_generated_catalog_relation(oid: Oid) -> bool {
    is_virtual_view(oid)
        || crate::stats::builtin_relation(oid.value()).is_some()
        || crate::engine::is_information_schema_relation(oid)
}

/// Returns the process-wide built-in function registry.
fn builtin_registry() -> &'static rusty_funcs::Registry {
    static BUILTINS: OnceLock<rusty_funcs::Registry> = OnceLock::new();
    BUILTINS.get_or_init(rusty_funcs::Registry::bootstrap)
}

/// Builds the rows of `pg_proc`: every built-in function from the registry
/// followed by every user-defined function in the catalog.
fn pg_proc_rows(catalog: &Catalog) -> Vec<Vec<Datum>> {
    let builtins = builtin_registry();
    let mut rows = Vec::with_capacity(builtins.len() + catalog.functions().count());

    for def in builtins.iter() {
        let kind = match def.kind {
            rusty_funcs::FunctionKind::Scalar => "f",
            rusty_funcs::FunctionKind::Aggregate => "a",
            rusty_funcs::FunctionKind::Window => "w",
        };
        let volatility = match def.volatility {
            rusty_funcs::Volatility::Immutable => "i",
            rusty_funcs::Volatility::Stable => "s",
            rusty_funcs::Volatility::Volatile => "v",
        };
        let arg_types = def
            .args
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        rows.push(vec![
            Datum::Oid(def.oid),
            Datum::Text(def.name.to_owned()),
            Datum::Oid(PG_CATALOG_NAMESPACE.value()),
            Datum::Oid(BOOTSTRAP_SUPERUSER.value()),
            Datum::Oid(def.ret),
            Datum::Text(arg_types),
            Datum::Text(def.name.to_owned()),
            Datum::Text(kind.to_owned()),
            Datum::Text(volatility.to_owned()),
            Datum::Bool(def.strict),
            Datum::Null,
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Float4(100.0),
            Datum::Float4(0.0),
            Datum::Null,
            Datum::Text("u".to_owned()),
        ]);
    }

    let mut user_functions: Vec<_> = catalog.functions().collect();
    user_functions.sort_by_key(|entry| entry.oid.value());
    for entry in user_functions {
        let arg_types = entry
            .arg_types
            .iter()
            .map(|oid| oid.value().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let acl = if entry.acl.is_empty() {
            Datum::Null
        } else {
            Datum::Text(entry.acl.to_text())
        };
        rows.push(vec![
            Datum::Oid(entry.oid.value()),
            Datum::Text(entry.name.clone()),
            Datum::Oid(entry.namespace.value()),
            Datum::Oid(entry.owner.value()),
            Datum::Oid(entry.return_type.value()),
            Datum::Text(arg_types),
            Datum::Text(entry.source.clone()),
            Datum::Text(entry.kind.code().to_string()),
            Datum::Text(entry.volatility.code().to_string()),
            Datum::Bool(entry.strict),
            acl,
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Float4(100.0),
            Datum::Float4(0.0),
            Datum::Null,
            Datum::Text("u".to_owned()),
        ]);
    }

    rows
}

/// Builds the rows of `pg_operator` from the built-in function registry.
fn pg_operator_rows() -> Vec<Vec<Datum>> {
    let builtins = builtin_registry();
    let mut seen = BTreeSet::new();
    let mut entries: Vec<(String, u32, u32, u32, Vec<Datum>)> = Vec::new();

    for def in builtins.iter() {
        if !PG18_OPERATOR_NAMES.contains(&def.name) {
            continue;
        }
        let left = def.args.first().copied().unwrap_or(0);
        let right = def.args.get(1).copied().unwrap_or(0);
        if !seen.insert((def.name, left, right)) {
            continue;
        }
        let row = vec![
            Datum::Oid(def.oid),
            Datum::Text(def.name.to_owned()),
            Datum::Oid(PG_CATALOG_NAMESPACE.value()),
            Datum::Oid(BOOTSTRAP_SUPERUSER.value()),
            Datum::Text("b".to_owned()),
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Oid(left),
            Datum::Oid(right),
            Datum::Oid(def.ret),
            Datum::Oid(0),
            Datum::Oid(0),
            Datum::RegProc(RegProc(def.oid)),
            Datum::RegProc(RegProc(0)),
            Datum::RegProc(RegProc(0)),
        ];
        entries.push((def.name.to_owned(), left, right, def.oid, row));
    }

    entries.sort_by(|left, right| {
        (&left.0, left.1, left.2, left.3).cmp(&(&right.0, right.1, right.2, right.3))
    });
    entries.into_iter().map(|entry| entry.4).collect()
}

/// Core types that have standard `btree` and `hash` operator classes.
const OPCLASS_TYPES: &[(&str, u32)] = &[
    ("bool", oid::OID_BOOL),
    ("int2", oid::OID_INT2),
    ("int4", oid::OID_INT4),
    ("int8", oid::OID_INT8),
    ("float4", oid::OID_FLOAT4),
    ("float8", oid::OID_FLOAT8),
    ("numeric", oid::OID_NUMERIC),
    ("text", oid::OID_TEXT),
    ("date", oid::OID_DATE),
    ("timestamp", oid::OID_TIMESTAMP),
    ("timestamptz", oid::OID_TIMESTAMPTZ),
];

/// Builds the rows of `pg_opclass` for the built-in `btree`, `hash` and
/// `gin` access methods.
fn pg_opclass_rows() -> Vec<Vec<Datum>> {
    const FAMILY_OID_BASE: u32 = 9_200;
    const OPCLASS_OID_BASE: u32 = 9_300;
    const GIN_FAMILY_OID_BASE: u32 = 9_500;
    const GIN_OPCLASS_OID_BASE: u32 = 9_600;
    // `anyarray`, the input type of the built-in `array_ops` operator class.
    const OID_ANYARRAY: u32 = 2_277;
    let methods = [
        rusty_catalog::access_method_oid("btree"),
        rusty_catalog::access_method_oid("hash"),
    ];
    let mut rows = Vec::with_capacity(OPCLASS_TYPES.len() * methods.len() + 4);
    for (method_index, method) in methods.iter().enumerate() {
        let Some(method) = method else {
            continue;
        };
        for (type_index, (type_name, type_oid)) in OPCLASS_TYPES.iter().enumerate() {
            let index = method_index * OPCLASS_TYPES.len() + type_index;
            rows.push(vec![
                Datum::Oid(OPCLASS_OID_BASE + index as u32),
                Datum::Oid(method.value()),
                Datum::Text(format!("{type_name}_ops")),
                Datum::Oid(PG_CATALOG_NAMESPACE.value()),
                Datum::Oid(BOOTSTRAP_SUPERUSER.value()),
                Datum::Oid(FAMILY_OID_BASE + index as u32),
                Datum::Oid(*type_oid),
                Datum::Bool(true),
                Datum::Oid(0),
            ]);
        }
    }
    if let Some(gin) = rusty_catalog::access_method_oid("gin") {
        let gin_types = [
            ("array_ops", OID_ANYARRAY),
            ("jsonb_ops", oid::OID_JSONB),
            ("jsonb_path_ops", oid::OID_JSONB),
            ("text_ops", oid::OID_TEXT),
        ];
        for (index, (name, type_oid)) in gin_types.iter().enumerate() {
            rows.push(vec![
                Datum::Oid(GIN_OPCLASS_OID_BASE + index as u32),
                Datum::Oid(gin.value()),
                Datum::Text((*name).to_owned()),
                Datum::Oid(PG_CATALOG_NAMESPACE.value()),
                Datum::Oid(BOOTSTRAP_SUPERUSER.value()),
                Datum::Oid(GIN_FAMILY_OID_BASE + index as u32),
                Datum::Oid(*type_oid),
                Datum::Bool(true),
                Datum::Oid(0),
            ]);
        }
    }
    rows
}

/// Returns the OID of an exact one-argument cast function, or zero when the
/// registry has no such function.
fn cast_function_oid(target_name: &str, source_oid: u32) -> u32 {
    builtin_registry()
        .lookup(target_name, &[source_oid])
        .ok()
        .filter(|def| {
            def.name == target_name && def.args.len() == 1 && def.args[0] == source_oid
        })
        .map_or(0, |def| def.oid)
}

/// Builds the rows of `pg_cast` for the common core-type conversions.
fn pg_cast_rows() -> Vec<Vec<Datum>> {
    const CAST_OID_BASE: u32 = 9_400;
    // (source type OID, target type name, target type OID, cast context)
    let casts: [(u32, &str, u32, char); 15] = [
        (oid::OID_INT2, "int4", oid::OID_INT4, 'i'),
        (oid::OID_INT4, "int8", oid::OID_INT8, 'i'),
        (oid::OID_INT2, "int8", oid::OID_INT8, 'i'),
        (oid::OID_INT4, "numeric", oid::OID_NUMERIC, 'i'),
        (oid::OID_INT8, "numeric", oid::OID_NUMERIC, 'i'),
        (oid::OID_INT4, "float4", oid::OID_FLOAT4, 'i'),
        (oid::OID_INT4, "float8", oid::OID_FLOAT8, 'i'),
        (oid::OID_NUMERIC, "float8", oid::OID_FLOAT8, 'i'),
        (oid::OID_FLOAT4, "float8", oid::OID_FLOAT8, 'i'),
        (oid::OID_DATE, "timestamp", oid::OID_TIMESTAMP, 'i'),
        (oid::OID_TIMESTAMP, "timestamptz", oid::OID_TIMESTAMPTZ, 'i'),
        (oid::OID_TIMESTAMPTZ, "timestamp", oid::OID_TIMESTAMP, 'a'),
        (oid::OID_TIMESTAMP, "date", oid::OID_DATE, 'a'),
        (oid::OID_REGCLASS, "oid", oid::OID_OID, 'i'),
        (oid::OID_TEXT, "varchar", oid::OID_VARCHAR, 'a'),
    ];
    casts
        .iter()
        .enumerate()
        .map(|(index, (source_oid, target_name, target_oid, context))| {
            let castfunc = cast_function_oid(target_name, *source_oid);
            let method = if castfunc == 0 {
                "i"
            } else {
                "f"
            };
            vec![
                Datum::Oid(CAST_OID_BASE + index as u32),
                Datum::Oid(*source_oid),
                Datum::Oid(*target_oid),
                Datum::Oid(castfunc),
                Datum::Text(context.to_string()),
                Datum::Text(method.to_owned()),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_policies` from the catalog's row-level security
/// policies.
fn pg_policies_rows(catalog: &Catalog, ddl: &DdlState) -> Vec<Vec<Datum>> {
    let mut entries: Vec<(String, String, String, Vec<Datum>)> = Vec::new();
    for policy in ddl.policies.values() {
        let Ok(relation) = catalog.relation_by_oid(Oid::new(policy.relation)) else {
            continue;
        };
        let Some(schema) = schema_name(catalog, relation) else {
            continue;
        };
        let roles = if policy.roles.is_empty() {
            vec![Datum::Text("public".to_owned())]
        } else {
            policy
                .roles
                .iter()
                .map(|role| Datum::Text(role.clone()))
                .collect()
        };
        let permissive = if policy.permissive {
            "PERMISSIVE"
        } else {
            "RESTRICTIVE"
        };
        let qual = policy
            .qual
            .as_ref()
            .map_or(Datum::Null, |qual| Datum::Text(qual.clone()));
        let with_check = policy
            .with_check
            .as_ref()
            .map_or(Datum::Null, |check| Datum::Text(check.clone()));
        let row = vec![
            Datum::Text(schema.clone()),
            Datum::Text(relation.name.clone()),
            Datum::Text(policy.name.clone()),
            Datum::Text(permissive.to_owned()),
            Datum::Array(roles),
            Datum::Text(policy.command.to_ascii_uppercase()),
            qual,
            with_check,
        ];
        entries.push((
            schema,
            relation.name.clone(),
            policy.name.clone(),
            row,
        ));
    }
    entries.sort_by(|left, right| (&left.0, &left.1, &left.2).cmp(&(&right.0, &right.1, &right.2)));
    entries.into_iter().map(|entry| entry.3).collect()
}

/// Estimates the average stored width of a column from its statistics.
fn estimated_width(column: &ColumnStatistics) -> i32 {
    if let Some(width) = column.avg_width {
        return width;
    }
    let total_weight: f64 = column
        .common_values
        .iter()
        .map(|(_, frequency)| *frequency)
        .sum();
    let width = if total_weight > 0.0 {
        column
            .common_values
            .iter()
            .map(|(value, frequency)| value.len() as f64 * *frequency)
            .sum::<f64>()
            / total_weight
    } else if let (Some(min), Some(max)) = (&column.min, &column.max) {
        (min.len() + max.len()) as f64 / 2.0
    } else {
        0.0
    };
    width.round().clamp(0.0, f64::from(i32::MAX)) as i32
}

/// Renders the most-common values of a column as a comma-separated list.
fn mcv_values(column: &ColumnStatistics) -> Option<String> {
    if column.common_values.is_empty() {
        None
    } else {
        Some(
            column
                .common_values
                .iter()
                .map(|(value, _)| value.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

/// Renders the most-common value frequencies of a column.
fn mcv_frequencies(column: &ColumnStatistics) -> Option<String> {
    if column.common_values.is_empty() {
        None
    } else {
        Some(
            column
                .common_values
                .iter()
                .map(|(_, frequency)| format!("{frequency:.6}"))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// Renders the value range of a column from its minimum and maximum.
fn histogram_bounds(column: &ColumnStatistics) -> Option<String> {
    match (&column.min, &column.max) {
        (Some(min), Some(max)) => Some(format!("{min} .. {max}")),
        (Some(min), None) => Some(min.clone()),
        (None, Some(max)) => Some(max.clone()),
        (None, None) => None,
    }
}

/// Builds the rows of `pg_statistic` from the statistics collected by
/// `ANALYZE`.
fn pg_statistic_rows(ddl: &DdlState) -> Vec<Vec<Datum>> {
    let mut rows = Vec::new();
    for (relation_oid, statistics) in &ddl.relation_statistics {
        for (attnum, column) in &statistics.columns {
            let values = mcv_values(column);
            let frequencies = mcv_frequencies(column);
            let bounds = histogram_bounds(column);
            let stakind1 = if values.is_some() { 1 } else { 0 };
            let stakind2 = if bounds.is_some() { 2 } else { 0 };
            rows.push(vec![
                Datum::Oid(*relation_oid),
                Datum::Int2(*attnum),
                Datum::Bool(false),
                Datum::Float4(column.null_fraction as f32),
                Datum::Int4(estimated_width(column)),
                Datum::Float4(column.distinct_count as f32),
                Datum::Int2(stakind1),
                Datum::Int2(stakind2),
                frequencies.map_or(Datum::Null, Datum::Text),
                values.map_or(Datum::Null, Datum::Text),
                Datum::Null,
                bounds.map_or(Datum::Null, Datum::Text),
            ]);
        }
    }
    rows
}

/// Builds the rows of the `pg_stats` view from the statistics collected by
/// `ANALYZE`.
fn pg_stats_rows(catalog: &Catalog, ddl: &DdlState) -> Vec<Vec<Datum>> {
    let mut entries: Vec<(String, String, i16, Vec<Datum>)> = Vec::new();
    for (relation_oid, statistics) in &ddl.relation_statistics {
        let Ok(relation) = catalog.relation_by_oid(Oid::new(*relation_oid)) else {
            continue;
        };
        let Some(schema) = schema_name(catalog, relation) else {
            continue;
        };
        for (attnum, column) in &statistics.columns {
            let Ok(attribute) = relation.attribute_by_number(*attnum) else {
                continue;
            };
            if attribute.dropped {
                continue;
            }
            let row = vec![
                Datum::Text(schema.clone()),
                Datum::Text(relation.name.clone()),
                Datum::Text(attribute.name.clone()),
                Datum::Bool(false),
                Datum::Float4(column.null_fraction as f32),
                Datum::Int4(estimated_width(column)),
                Datum::Float4(column.distinct_count as f32),
                mcv_values(column).map_or(Datum::Null, Datum::Text),
                mcv_frequencies(column).map_or(Datum::Null, Datum::Text),
                histogram_bounds(column).map_or(Datum::Null, Datum::Text),
                column.correlation.map_or(Datum::Null, |value| Datum::Float4(value as f32)),
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ];
            entries.push((schema.clone(), relation.name.clone(), *attnum, row));
        }
    }
    entries.sort_by(|left, right| (&left.0, &left.1, left.2).cmp(&(&right.0, &right.1, right.2)));
    entries.into_iter().map(|entry| entry.3).collect()
}

/// Converts an optional text field into a text datum or NULL.
fn optional_text_datum(value: Option<String>) -> Datum {
    value.map_or(Datum::Null, Datum::Text)
}

/// Converts seconds since the Unix epoch to a `timestamptz` datum.
fn timestamp_datum(seconds: u64) -> Datum {
    const POSTGRES_EPOCH_UNIX_SECS: i64 = 946_684_800;
    let micros = (seconds as i64)
        .saturating_sub(POSTGRES_EPOCH_UNIX_SECS)
        .saturating_mul(1_000_000);
    Datum::TimestampTz(TimestampTz::from_micros(micros))
}

/// Builds the rows of `pg_prepared_xacts` from the prepared-transaction
/// registry.
pub(crate) fn pg_prepared_xacts_rows(
    catalog: &Catalog,
    prepared: &rusty_txn::PreparedTransactions,
) -> Vec<Vec<Datum>> {
    let fallback_owner = catalog
        .role_by_oid(BOOTSTRAP_SUPERUSER)
        .map(|role| role.name.clone())
        .unwrap_or_else(|_| "postgres".to_owned());
    let fallback_database = catalog
        .database("postgres")
        .map(|database| database.name.clone())
        .ok()
        .or_else(|| catalog.databases().next().map(|database| database.name.clone()))
        .unwrap_or_else(|| "postgres".to_owned());
    prepared
        .list()
        .into_iter()
        .map(|entry| {
            let owner = if entry.owner.is_empty() {
                fallback_owner.clone()
            } else {
                entry.owner.clone()
            };
            let database = if entry.database.is_empty() {
                fallback_database.clone()
            } else {
                entry.database.clone()
            };
            vec![
                Datum::Xid(Xid(entry.xid)),
                Datum::Text(entry.gid),
                timestamp_datum(entry.prepared_at),
                Datum::Text(owner),
                Datum::Text(database),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_available_extensions` from the built-in extension
/// definitions and the installed extension metadata.
pub(crate) fn pg_available_extensions_rows(ddl: &DdlState) -> Vec<Vec<Datum>> {
    crate::extension::BUILTIN_EXTENSIONS
        .iter()
        .map(|extension| {
            let installed = ddl
                .extensions
                .values()
                .find(|meta| meta.name == extension.name)
                .map_or(Datum::Null, |meta| Datum::Text(meta.version.clone()));
            vec![
                Datum::Text(extension.name.to_owned()),
                Datum::Text(extension.default_version.to_owned()),
                installed,
                Datum::Text(extension.comment.to_owned()),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_event_trigger` from the event trigger metadata.
fn pg_event_trigger_rows(ddl: &DdlState) -> Vec<Vec<Datum>> {
    let mut entries: Vec<_> = ddl.event_triggers.values().collect();
    entries.sort_by(|left, right| {
        (left.oid, left.name.as_str()).cmp(&(right.oid, right.name.as_str()))
    });
    entries
        .into_iter()
        .map(|meta| {
            let tags = if meta.when_tags.is_empty() {
                Datum::Null
            } else {
                Datum::Array(
                    meta.when_tags
                        .iter()
                        .map(|tag| Datum::Text(tag.clone()))
                        .collect(),
                )
            };
            vec![
                Datum::Oid(meta.oid),
                Datum::Text(meta.name.clone()),
                Datum::Text(meta.event.clone()),
                Datum::Oid(meta.owner),
                Datum::Oid(meta.function_oid),
                Datum::Text(if meta.enabled { "O" } else { "D" }.to_owned()),
                tags,
            ]
        })
        .collect()
}

/// Builds the rows of `pg_config`.
fn pg_config_rows() -> Vec<Vec<Datum>> {
    rusty_funcs::server_config_entries()
        .into_iter()
        .map(|entry| vec![Datum::Text(entry.name), Datum::Text(entry.setting)])
        .collect()
}

/// Builds the rows of `pg_prepared_statements`.
fn pg_prepared_statements_rows(context: Option<&rusty_funcs::SessionContext>) -> Vec<Vec<Datum>> {
    let Some(context) = context else {
        return Vec::new();
    };
    context
        .prepared_statements
        .iter()
        .map(|entry| {
            vec![
                Datum::Text(entry.name.clone()),
                Datum::Text(entry.statement.clone()),
                timestamp_datum(entry.prepare_time),
                Datum::Array(
                    entry
                        .parameter_types
                        .iter()
                        .cloned()
                        .map(Datum::Text)
                        .collect(),
                ),
                entry.result_types.as_ref().map_or(Datum::Null, |types| {
                    Datum::Array(types.iter().cloned().map(Datum::Text).collect())
                }),
                Datum::Bool(entry.from_sql),
                Datum::Int8(entry.generic_plans),
                Datum::Int8(entry.custom_plans),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_timezone_names`.
fn pg_timezone_names_rows() -> Vec<Vec<Datum>> {
    rusty_funcs::timezone_names()
        .into_iter()
        .map(|entry| {
            vec![
                Datum::Text(entry.name),
                Datum::Text(entry.abbrev),
                Datum::Interval(Interval::new(
                    0,
                    0,
                    i64::from(entry.utc_offset).saturating_mul(1_000_000),
                )),
                Datum::Bool(entry.is_dst),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_timezone_abbrevs`.
fn pg_timezone_abbrevs_rows() -> Vec<Vec<Datum>> {
    rusty_funcs::timezone_abbrevs()
        .into_iter()
        .map(|entry| {
            vec![
                Datum::Text(entry.abbrev),
                Datum::Interval(Interval::new(
                    0,
                    0,
                    i64::from(entry.utc_offset).saturating_mul(1_000_000),
                )),
                Datum::Bool(entry.is_dst),
            ]
        })
        .collect()
}

/// Builds the rows of `pg_cursors`.
fn pg_cursors_rows(context: Option<&rusty_funcs::SessionContext>) -> Vec<Vec<Datum>> {
    let Some(context) = context else {
        return Vec::new();
    };
    context
        .cursors
        .iter()
        .map(|entry| {
            vec![
                Datum::Text(entry.name.clone()),
                Datum::Text(entry.statement.clone()),
                Datum::Bool(entry.is_holdable),
                Datum::Bool(entry.is_binary),
                Datum::Bool(entry.is_scrollable),
                timestamp_datum(entry.creation_time),
            ]
        })
        .collect()
}

/// Returns the configured `hba_file` path, or `PGDATA/pg_hba.conf`.
fn hba_file_path() -> Option<std::path::PathBuf> {
    let configured = rusty_funcs::session_context()
        .and_then(|context| context.setting("hba_file").map(str::to_owned))
        .filter(|value| !value.is_empty());
    match configured {
        Some(path) => Some(std::path::PathBuf::from(path)),
        None => rusty_funcs::data_directory().map(|dir| {
            std::path::Path::new(&dir).join("pg_hba.conf")
        }),
    }
}

/// Returns the path of `PGDATA/pg_ident.conf`.
fn ident_file_path() -> Option<std::path::PathBuf> {
    rusty_funcs::data_directory()
        .map(|dir| std::path::Path::new(&dir).join("pg_ident.conf"))
}

/// Splits a comma-separated HBA name list into a text array datum.
fn hba_name_list(field: &str) -> Datum {
    Datum::Array(
        field
            .split(',')
            .map(|part| Datum::Text(part.trim().to_owned()))
            .collect(),
    )
}

/// Converts a CIDR prefix length to a printable netmask.
fn prefix_netmask(address: &str, prefix: u32) -> String {
    if address.contains(':') {
        let mut groups = [0u16; 8];
        let mut remaining = prefix;
        for group in &mut groups {
            if remaining >= 16 {
                *group = 0xffff;
                remaining -= 16;
            } else if remaining > 0 {
                *group = 0xffffu16 << (16 - remaining);
                remaining = 0;
            }
        }
        groups
            .iter()
            .map(|group| format!("{group:x}"))
            .collect::<Vec<_>>()
            .join(":")
    } else if prefix >= 32 {
        "255.255.255.255".to_owned()
    } else if prefix == 0 {
        "0.0.0.0".to_owned()
    } else {
        let mask = u32::MAX << (32 - prefix);
        format!(
            "{}.{}.{}.{}",
            mask >> 24,
            (mask >> 16) & 0xff,
            (mask >> 8) & 0xff,
            mask & 0xff
        )
    }
}

/// Builds the rows of `pg_hba_file_rules` from `pg_hba.conf`.
pub(crate) fn pg_hba_file_rules_rows() -> Vec<Vec<Datum>> {
    let Some(path) = hba_file_path() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let file_name = path.to_string_lossy().into_owned();
    let mut rows = Vec::new();
    let mut rule_number = 0i32;
    for (index, raw) in contents.lines().enumerate() {
        let stripped = raw.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        rule_number += 1;
        let line_number = i32::try_from(index + 1).unwrap_or(i32::MAX);
        let fields: Vec<&str> = stripped.split_whitespace().collect();
        let kind = fields[0].to_ascii_lowercase();
        let mut database = Datum::Null;
        let mut user_name = Datum::Null;
        let mut address = Datum::Null;
        let mut netmask = Datum::Null;
        let mut auth_method = Datum::Null;
        let mut options = Datum::Null;
        let mut error = Datum::Null;
        if kind == "local" && fields.len() >= 4 {
            database = hba_name_list(fields[1]);
            user_name = hba_name_list(fields[2]);
            auth_method = Datum::Text(fields[3].to_owned());
            if fields.len() > 4 {
                options = Datum::Array(
                    fields[4..]
                        .iter()
                        .map(|value| Datum::Text((*value).to_owned()))
                        .collect(),
                );
            }
        } else if matches!(kind.as_str(), "host" | "hostssl" | "hostnossl") && fields.len() >= 5 {
            database = hba_name_list(fields[1]);
            user_name = hba_name_list(fields[2]);
            let (addr, mask) = match fields[3].split_once('/') {
                Some((addr, prefix)) => {
                    let prefix = prefix.parse::<u32>().ok();
                    (
                        addr.to_owned(),
                        prefix.map(|prefix| prefix_netmask(addr, prefix)),
                    )
                }
                None => (fields[3].to_owned(), None),
            };
            address = Datum::Text(addr);
            netmask = mask.map_or(Datum::Null, Datum::Text);
            auth_method = Datum::Text(fields[4].to_owned());
            if fields.len() > 5 {
                options = Datum::Array(
                    fields[5..]
                        .iter()
                        .map(|value| Datum::Text((*value).to_owned()))
                        .collect(),
                );
            }
        } else {
            error = Datum::Text(format!(
                "invalid pg_hba.conf line {line_number}: expected TYPE DATABASE USER ADDRESS METHOD"
            ));
        }
        rows.push(vec![
            Datum::Int4(rule_number),
            Datum::Text(file_name.clone()),
            Datum::Int4(line_number),
            Datum::Text(kind),
            database,
            user_name,
            address,
            netmask,
            auth_method,
            options,
            error,
        ]);
    }
    rows
}

/// Builds the rows of `pg_ident_file_mappings` from `pg_ident.conf`.
pub(crate) fn pg_ident_file_mappings_rows() -> Vec<Vec<Datum>> {
    let Some(path) = ident_file_path() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let file_name = path.to_string_lossy().into_owned();
    let mut rows = Vec::new();
    let mut map_number = 0i32;
    for (index, raw) in contents.lines().enumerate() {
        let stripped = raw.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        map_number += 1;
        let line_number = i32::try_from(index + 1).unwrap_or(i32::MAX);
        let fields: Vec<&str> = stripped.split_whitespace().collect();
        if fields.len() < 3 {
            rows.push(vec![
                Datum::Int4(map_number),
                Datum::Text(file_name.clone()),
                Datum::Int4(line_number),
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Text(format!(
                    "invalid pg_ident.conf line {line_number}: expected MAPNAME SYSTEM-USERNAME PG-USERNAME"
                )),
            ]);
        } else {
            rows.push(vec![
                Datum::Int4(map_number),
                Datum::Text(file_name.clone()),
                Datum::Int4(line_number),
                Datum::Text(fields[0].to_owned()),
                Datum::Text(fields[1].to_owned()),
                Datum::Text(fields[2].to_owned()),
                Datum::Null,
            ]);
        }
    }
    rows
}

/// Rows of the publication catalogs used to expand publication tables.
#[derive(Clone, Debug, Default)]
pub(crate) struct PublicationSnapshot {
    pub(crate) publications: Vec<Vec<Datum>>,
    pub(crate) relations: Vec<Vec<Datum>>,
    pub(crate) namespaces: Vec<Vec<Datum>>,
}

fn catalog_row_oid(row: &[Datum], index: usize) -> Option<u32> {
    match row.get(index) {
        Some(Datum::Oid(value)) => Some(*value),
        Some(Datum::Int4(value)) => u32::try_from(*value).ok(),
        Some(Datum::Int8(value)) => u32::try_from(*value).ok(),
        _ => None,
    }
}

fn catalog_row_text(row: &[Datum], index: usize) -> Option<String> {
    match row.get(index) {
        Some(Datum::Text(value)) => Some(value.clone()),
        _ => None,
    }
}

fn catalog_row_bool(row: &[Datum], index: usize) -> Option<bool> {
    match row.get(index) {
        Some(Datum::Bool(value)) => Some(*value),
        _ => None,
    }
}

fn is_publishable_relation(relation: &Relation) -> bool {
    matches!(relation.relkind, RelKind::Table | RelKind::PartitionedTable)
        && !relation.is_system()
        && relation.persistence == Persistence::Permanent
        && relation.oid >= FIRST_NORMAL_OBJECT_ID
}

/// Expands publications, their table memberships and schema memberships into
/// publication table rows.
pub(crate) fn publication_tables(
    catalog: &Catalog,
    snapshot: &PublicationSnapshot,
) -> Vec<rusty_funcs::replication::PublicationTableRow> {
    let mut rows = Vec::new();
    for publication in &snapshot.publications {
        let Some(pubid) = catalog_row_oid(publication, 0) else {
            continue;
        };
        let Some(pubname) = catalog_row_text(publication, 1) else {
            continue;
        };
        let all_tables = catalog_row_bool(publication, 3).unwrap_or(false);
        let mut relids = BTreeSet::new();
        if all_tables {
            for relation in catalog.relations() {
                if is_publishable_relation(relation) {
                    relids.insert(relation.oid.value());
                }
            }
        } else {
            for entry in &snapshot.relations {
                if catalog_row_oid(entry, 1) == Some(pubid)
                    && let Some(relid) = catalog_row_oid(entry, 2)
                    && let Ok(relation) = catalog.relation_by_oid(Oid::new(relid))
                    && is_publishable_relation(relation)
                {
                    relids.insert(relid);
                }
            }
            for entry in &snapshot.namespaces {
                if catalog_row_oid(entry, 1) == Some(pubid)
                    && let Some(namespace) = catalog_row_oid(entry, 2)
                {
                    for relation in catalog.relations() {
                        if relation.namespace.value() == namespace
                            && is_publishable_relation(relation)
                        {
                            relids.insert(relation.oid.value());
                        }
                    }
                }
            }
        }
        for relid in relids {
            let Ok(relation) = catalog.relation_by_oid(Oid::new(relid)) else {
                continue;
            };
            let Some(schema) = schema_name(catalog, relation) else {
                continue;
            };
            rows.push(rusty_funcs::replication::PublicationTableRow {
                pubname: pubname.clone(),
                schemaname: schema,
                tablename: relation.name.clone(),
                relid,
            });
        }
    }
    rows.sort_by(|left, right| {
        (&left.pubname, &left.schemaname, &left.tablename, left.relid).cmp(&(
            &right.pubname,
            &right.schemaname,
            &right.tablename,
            right.relid,
        ))
    });
    rows
}

/// Names of the publications in a snapshot.
pub(crate) fn publication_names(snapshot: &PublicationSnapshot) -> BTreeSet<String> {
    snapshot
        .publications
        .iter()
        .filter_map(|row| catalog_row_text(row, 1))
        .collect()
}

/// Generates the rows of every virtual `pg_catalog` view.
pub(crate) fn rows(
    catalog: &Catalog,
    ddl: &DdlState,
    prepared: &rusty_txn::PreparedTransactions,
    publications: &PublicationSnapshot,
) -> BTreeMap<u32, Vec<Vec<Datum>>> {
    let mut out = BTreeMap::new();
    out.insert(PG_PROC_RELATION.value(), pg_proc_rows(catalog));

    let mut relations: Vec<&Relation> = catalog.relations().collect();
    relations.sort_by(|left, right| {
        let left_key = (schema_name(catalog, left), left.name.clone());
        let right_key = (schema_name(catalog, right), right.name.clone());
        left_key.cmp(&right_key)
    });

    let mut tables_rows = Vec::new();
    let mut views_rows = Vec::new();
    let mut matviews_rows = Vec::new();
    for relation in &relations {
        if is_generated_catalog_relation(relation.oid) {
            continue;
        }
        let Some(schema) = schema_name(catalog, relation) else {
            continue;
        };
        let owner = role_name(catalog, relation.owner);
        match relation.relkind {
            RelKind::Table | RelKind::PartitionedTable => {
                tables_rows.push(vec![
                    Datum::Text(schema),
                    Datum::Text(relation.name.clone()),
                    Datum::Text(owner),
                    tablespace_datum(ddl, relation.options.tablespace),
                    Datum::Bool(has_indexes(catalog, relation.oid)),
                    Datum::Bool(false),
                    Datum::Bool(has_triggers(ddl, relation.oid)),
                    Datum::Bool(relation.row_security),
                ]);
            }
            RelKind::View => {
                let definition = ddl
                    .views
                    .get(&relation.oid.value())
                    .map(|view| view.query.clone())
                    .unwrap_or_default();
                views_rows.push(vec![
                    Datum::Text(schema),
                    Datum::Text(relation.name.clone()),
                    Datum::Text(owner),
                    Datum::Text(definition),
                ]);
            }
            RelKind::MaterializedView => {
                let (ispopulated, definition) = match ddl.views.get(&relation.oid.value()) {
                    Some(view) => (view.populated, view.query.clone()),
                    None => (true, String::new()),
                };
                matviews_rows.push(vec![
                    Datum::Text(schema),
                    Datum::Text(relation.name.clone()),
                    Datum::Text(owner),
                    tablespace_datum(ddl, relation.options.tablespace),
                    Datum::Bool(has_indexes(catalog, relation.oid)),
                    Datum::Bool(ispopulated),
                    Datum::Text(definition),
                ]);
            }
            _ => {}
        }
    }
    out.insert(PG_TABLES_OID, tables_rows);
    out.insert(PG_VIEWS_OID, views_rows);
    out.insert(PG_MATVIEWS_OID, matviews_rows);

    let mut index_rows = Vec::new();
    let mut indexes: Vec<_> = catalog.indexes().collect();
    indexes.sort_by(|left, right| {
        let left_key = (
            catalog
                .relation_by_oid(left.relation)
                .ok()
                .and_then(|relation| schema_name(catalog, relation)),
            left.name.clone(),
            left.oid.value(),
        );
        let right_key = (
            catalog
                .relation_by_oid(right.relation)
                .ok()
                .and_then(|relation| schema_name(catalog, relation)),
            right.name.clone(),
            right.oid.value(),
        );
        left_key.cmp(&right_key)
    });
    for index in indexes {
        let Ok(table) = catalog.relation_by_oid(index.relation) else {
            continue;
        };
        if !matches!(
            table.relkind,
            RelKind::Table | RelKind::MaterializedView | RelKind::PartitionedTable
        ) {
            continue;
        }
        let Some(schema) = schema_name(catalog, table) else {
            continue;
        };
        let tablespace = catalog
            .relation_by_oid(index.oid)
            .map(|relation| tablespace_datum(ddl, relation.options.tablespace))
            .unwrap_or(Datum::Null);
        let definition = catalog.indexdef(index.oid).unwrap_or_default();
        index_rows.push(vec![
            Datum::Text(schema),
            Datum::Text(table.name.clone()),
            Datum::Text(index.name.clone()),
            tablespace,
            Datum::Text(definition),
        ]);
    }
    out.insert(PG_INDEXES_OID, index_rows);

    let mut roles: Vec<_> = catalog.roles().collect();
    roles.sort_by_key(|role| role.oid.value());
    let roles_rows = roles
        .into_iter()
        .map(|role| {
            vec![
                Datum::Text(role.name.clone()),
                Datum::Bool(role.superuser),
                Datum::Bool(role.inherit),
                Datum::Bool(role.create_role),
                Datum::Bool(role.create_db),
                Datum::Bool(role.login),
                Datum::Bool(role.replication),
                Datum::Bool(role.bypass_rls),
                Datum::Int4(role.connection_limit),
                Datum::Text("********".to_owned()),
                Datum::Null,
                Datum::Null,
                Datum::Oid(role.oid.value()),
            ]
        })
        .collect();
    out.insert(PG_ROLES_OID, roles_rows);

    let session_settings: BTreeMap<String, String> = match rusty_funcs::session_context() {
        Some(context) => context.settings.into_iter().collect(),
        None => GucMap::with_defaults()
            .settings()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
    };
    let mut setting_names: BTreeSet<String> = GUC_DEFINITIONS
        .iter()
        .map(|def| def.name.to_owned())
        .collect();
    setting_names.extend(session_settings.keys().cloned());
    let setting_details = rusty_funcs::session_setting_details();
    let settings_rows = if setting_details.is_empty() {
        setting_names
            .into_iter()
            .map(|name| {
                let setting = session_settings
                    .get(&name)
                    .cloned()
                    .or_else(|| guc_definition(&name).map(|def| def.default_value.to_owned()))
                    .unwrap_or_default();
                vec![
                    Datum::Text(name),
                    Datum::Text(setting.clone()),
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    Datum::Text("user".to_owned()),
                    Datum::Text("string".to_owned()),
                    Datum::Text("default".to_owned()),
                    Datum::Null,
                    Datum::Null,
                    Datum::Null,
                    Datum::Text(setting.clone()),
                    Datum::Text(setting),
                    Datum::Null,
                    Datum::Null,
                    Datum::Bool(false),
                ]
            })
            .collect()
    } else {
        setting_details
            .into_iter()
            .map(|detail| {
                vec![
                    Datum::Text(detail.name),
                    Datum::Text(detail.setting),
                    optional_text_datum(detail.unit),
                    optional_text_datum(detail.category),
                    optional_text_datum(detail.short_desc),
                    optional_text_datum(detail.extra_desc),
                    optional_text_datum(detail.context),
                    optional_text_datum(detail.vartype),
                    optional_text_datum(detail.source),
                    optional_text_datum(detail.min_val),
                    optional_text_datum(detail.max_val),
                    detail.enumvals.map_or(Datum::Null, |values| {
                        Datum::Array(values.into_iter().map(Datum::Text).collect())
                    }),
                    optional_text_datum(detail.boot_val),
                    optional_text_datum(detail.reset_val),
                    optional_text_datum(detail.sourcefile),
                    detail
                        .sourceline
                        .map_or(Datum::Null, |line| Datum::Int4(line)),
                    Datum::Bool(detail.pending_restart),
                ]
            })
            .collect()
    };
    out.insert(PG_SETTINGS_OID, settings_rows);

    let mut sequence_rows: Vec<(String, String, Vec<Datum>)> = Vec::new();
    for meta in ddl.sequences.values() {
        let Ok(relation) = catalog.relation_by_oid(Oid::new(meta.oid)) else {
            continue;
        };
        let Some(schema) = schema_name(catalog, relation) else {
            continue;
        };
        let owner = role_name(catalog, relation.owner);
        let last_value = if meta.is_called {
            Datum::Int8(meta.last_value)
        } else {
            Datum::Null
        };
        sequence_rows.push((
            schema.clone(),
            relation.name.clone(),
            vec![
                Datum::Text(schema),
                Datum::Text(relation.name.clone()),
                Datum::Text(owner),
                Datum::RegType(RegType(meta.data_type)),
                Datum::Int8(meta.start),
                Datum::Int8(meta.min_value),
                Datum::Int8(meta.max_value),
                Datum::Int8(meta.increment),
                Datum::Bool(meta.cycle),
                Datum::Int8(meta.cache),
                last_value,
            ],
        ));
    }
    sequence_rows.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    out.insert(
        PG_SEQUENCES_OID,
        sequence_rows.into_iter().map(|(_, _, row)| row).collect(),
    );

    out.insert(PG_OPERATOR_OID, pg_operator_rows());
    out.insert(PG_OPCLASS_OID, pg_opclass_rows());
    out.insert(PG_CAST_OID, pg_cast_rows());
    out.insert(PG_POLICIES_OID, pg_policies_rows(catalog, ddl));
    out.insert(PG_STATISTIC_RELATION.value(), pg_statistic_rows(ddl));
    out.insert(PG_STATS_OID, pg_stats_rows(catalog, ddl));
    out.insert(PG_PREPARED_XACTS_OID, pg_prepared_xacts_rows(catalog, prepared));
    out.insert(
        PG_AVAILABLE_EXTENSIONS_OID,
        pg_available_extensions_rows(ddl),
    );
    out.insert(PG_EVENT_TRIGGER_OID, pg_event_trigger_rows(ddl));
    let session = rusty_funcs::session_context();
    out.insert(PG_CONFIG_OID, pg_config_rows());
    out.insert(
        PG_PREPARED_STATEMENTS_OID,
        pg_prepared_statements_rows(session.as_ref()),
    );
    out.insert(PG_TIMEZONE_NAMES_OID, pg_timezone_names_rows());
    out.insert(PG_TIMEZONE_ABBREVS_OID, pg_timezone_abbrevs_rows());
    out.insert(PG_CURSORS_OID, pg_cursors_rows(session.as_ref()));
    out.insert(PG_HBA_FILE_RULES_OID, pg_hba_file_rules_rows());
    out.insert(
        PG_IDENT_FILE_MAPPINGS_OID,
        pg_ident_file_mappings_rows(),
    );
    out.insert(
        PG_REPLICATION_SLOTS_OID,
        rusty_funcs::replication::replication_slot_view_rows().unwrap_or_default(),
    );
    out.insert(
        PG_PUBLICATION_TABLES_OID,
        publication_tables(catalog, publications)
            .into_iter()
            .map(|entry| {
                vec![
                    Datum::Text(entry.pubname),
                    Datum::Text(entry.schemaname),
                    Datum::Text(entry.tablename),
                ]
            })
            .collect(),
    );
    out.insert(
        PG_TS_CONFIG_OID,
        rusty_funcs::all_configurations()
            .into_iter()
            .map(|configuration| {
                vec![
                    Datum::Oid(configuration.oid),
                    Datum::Text(configuration.name),
                    Datum::Oid(rusty_catalog::PG_CATALOG_NAMESPACE.value()),
                    Datum::Oid(rusty_catalog::BOOTSTRAP_SUPERUSER.value()),
                    Datum::Oid(configuration.parser),
                ]
            })
            .collect(),
    );
    out.insert(
        PG_REPLICATION_ORIGIN_OID,
        rusty_funcs::origin::origin_view_rows().unwrap_or_default(),
    );
    out.insert(
        PG_REPLICATION_ORIGIN_STATUS_OID,
        rusty_funcs::origin::origin_status_rows().unwrap_or_default(),
    );
    out
}
