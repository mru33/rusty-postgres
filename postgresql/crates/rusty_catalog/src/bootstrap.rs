//! Bootstrap definitions for an empty cluster.
//!
//! These are the Rust equivalent of PostgreSQL's `postgres.bki`: the fixed
//! catalog rows that `initdb` would write into a fresh data directory. Only
//! metadata is defined here; no storage files are created.

use rusty_types::oid as pg;

use crate::catalog::Catalog;
use crate::database::DatabaseEntry;
use crate::depend::{Dependency, DependencyKind, ObjectAddress};
use crate::error::CatalogError;
use crate::namespace::Namespace;
use crate::oid::{
    BOOTSTRAP_SUPERUSER, OID_ACLITEM, OID_ACLITEM_ARRAY, OID_ANY, OID_BPCHAR, OID_CID,
    OID_INT2VECTOR, OID_OIDVECTOR, OID_PG_NODE_TREE, OID_RECORD, OID_TEXT_ARRAY, OID_UNKNOWN,
    OID_VARCHAR, OID_VOID, OID_XID, OID_XID8, Oid, PG_AM_RELATION, PG_ATTRIBUTE_RELATION,
    PG_AUTHID_RELATION, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION, PG_CONSTRAINT_RELATION,
    PG_DATABASE_OWNER_ROLE, PG_DATABASE_RELATION, PG_DEPEND_RELATION, PG_INDEX_RELATION,
    PG_NAMESPACE_RELATION, PG_PROC_RELATION, PG_TOAST_NAMESPACE, PG_TYPE_RELATION,
    POSTGRES_DATABASE, PUBLIC_NAMESPACE, TEMPLATE0_DATABASE, TEMPLATE1_DATABASE,
};
use crate::relation::{Attribute, Persistence, RelKind, Relation, RelationOptions};
use crate::role::RoleEntry;
use crate::type_entry::{TypeCategory, TypeEntry};

// Type OIDs used by catalog columns. Values that `rusty_types` already defines
// are taken from it so there is a single source of truth.
const BOOL: Oid = Oid::new(pg::OID_BOOL);
const BYTEA: Oid = Oid::new(pg::OID_BYTEA);
const CHAR: Oid = Oid::new(pg::OID_CHAR);
const NAME: Oid = Oid::new(pg::OID_NAME);
const INT8: Oid = Oid::new(pg::OID_INT8);
const INT2: Oid = Oid::new(pg::OID_INT2);
const INT2VECTOR: Oid = OID_INT2VECTOR;
const INT4: Oid = Oid::new(pg::OID_INT4);
const TEXT: Oid = Oid::new(pg::OID_TEXT);
const OID: Oid = Oid::new(pg::OID_OID);
const XID: Oid = OID_XID;
const CID: Oid = OID_CID;
const OIDVECTOR: Oid = OID_OIDVECTOR;
const JSON: Oid = Oid::new(pg::OID_JSON);
const FLOAT4: Oid = Oid::new(pg::OID_FLOAT4);
const FLOAT8: Oid = Oid::new(pg::OID_FLOAT8);
const UNKNOWN: Oid = OID_UNKNOWN;
const BPCHAR: Oid = OID_BPCHAR;
const VARCHAR: Oid = OID_VARCHAR;
const DATE: Oid = Oid::new(pg::OID_DATE);
const TIME: Oid = Oid::new(pg::OID_TIME);
const TIMESTAMP: Oid = Oid::new(pg::OID_TIMESTAMP);
const TIMESTAMPTZ: Oid = Oid::new(pg::OID_TIMESTAMPTZ);
const INTERVAL: Oid = Oid::new(pg::OID_INTERVAL);
const NUMERIC: Oid = Oid::new(pg::OID_NUMERIC);
const RECORD: Oid = OID_RECORD;
const VOID: Oid = OID_VOID;
const UUID: Oid = Oid::new(pg::OID_UUID);
const JSONB: Oid = Oid::new(pg::OID_JSONB);
const ACLITEM: Oid = OID_ACLITEM;
const ACLITEM_ARRAY: Oid = OID_ACLITEM_ARRAY;
const PG_NODE_TREE: Oid = OID_PG_NODE_TREE;
const XID8: Oid = OID_XID8;
const ANY: Oid = OID_ANY;
const TEXT_ARRAY: Oid = OID_TEXT_ARRAY;
const OID_ARRAY: Oid = Oid::new(1028);
const CHAR_ARRAY: Oid = Oid::new(1002);
const INT2_ARRAY: Oid = Oid::new(1005);

/// A core type and its array type.
struct CoreType {
    oid: Oid,
    name: &'static str,
    array_oid: Oid,
    typlen: i16,
    typbyval: bool,
    category: TypeCategory,
}

/// The `pg_type` rows created by bootstrap.
///
/// The OIDs match stock PostgreSQL. Array OIDs are also PostgreSQL's, and an
/// array entry is generated for every type that has one.
const CORE_TYPES: &[CoreType] = &[
    CoreType {
        oid: BOOL,
        name: "bool",
        array_oid: Oid::new(1000),
        typlen: 1,
        typbyval: true,
        category: TypeCategory::Boolean,
    },
    CoreType {
        oid: BYTEA,
        name: "bytea",
        array_oid: Oid::new(1001),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: CHAR,
        name: "char",
        array_oid: CHAR_ARRAY,
        typlen: 1,
        typbyval: true,
        category: TypeCategory::String,
    },
    CoreType {
        oid: NAME,
        name: "name",
        array_oid: Oid::new(1003),
        typlen: 64,
        typbyval: false,
        category: TypeCategory::String,
    },
    CoreType {
        oid: INT8,
        name: "int8",
        array_oid: Oid::new(1016),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: INT2,
        name: "int2",
        array_oid: INT2_ARRAY,
        typlen: 2,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: INT2VECTOR,
        name: "int2vector",
        array_oid: Oid::new(1006),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Array,
    },
    CoreType {
        oid: INT4,
        name: "int4",
        array_oid: Oid::new(1007),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: TEXT,
        name: "text",
        array_oid: TEXT_ARRAY,
        typlen: -1,
        typbyval: false,
        category: TypeCategory::String,
    },
    CoreType {
        oid: OID,
        name: "oid",
        array_oid: OID_ARRAY,
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: XID,
        name: "xid",
        array_oid: Oid::new(1011),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::User,
    },
    CoreType {
        oid: CID,
        name: "cid",
        array_oid: Oid::new(1012),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::User,
    },
    CoreType {
        oid: OIDVECTOR,
        name: "oidvector",
        array_oid: Oid::new(1013),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Array,
    },
    CoreType {
        oid: JSON,
        name: "json",
        array_oid: Oid::new(199),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: FLOAT4,
        name: "float4",
        array_oid: Oid::new(1021),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: FLOAT8,
        name: "float8",
        array_oid: Oid::new(1022),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: UNKNOWN,
        name: "unknown",
        array_oid: Oid::INVALID,
        typlen: -2,
        typbyval: false,
        category: TypeCategory::Unknown,
    },
    CoreType {
        oid: BPCHAR,
        name: "bpchar",
        array_oid: Oid::new(1014),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::String,
    },
    CoreType {
        oid: VARCHAR,
        name: "varchar",
        array_oid: Oid::new(1015),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::String,
    },
    CoreType {
        oid: ACLITEM,
        name: "aclitem",
        array_oid: ACLITEM_ARRAY,
        typlen: 12,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: DATE,
        name: "date",
        array_oid: Oid::new(1182),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::DateTime,
    },
    CoreType {
        oid: TIME,
        name: "time",
        array_oid: Oid::new(1183),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::DateTime,
    },
    CoreType {
        oid: TIMESTAMP,
        name: "timestamp",
        array_oid: Oid::new(1115),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::DateTime,
    },
    CoreType {
        oid: TIMESTAMPTZ,
        name: "timestamptz",
        array_oid: Oid::new(1185),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::DateTime,
    },
    CoreType {
        oid: INTERVAL,
        name: "interval",
        array_oid: Oid::new(1187),
        typlen: 16,
        typbyval: false,
        category: TypeCategory::Timespan,
    },
    CoreType {
        oid: NUMERIC,
        name: "numeric",
        array_oid: Oid::new(1231),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: RECORD,
        name: "record",
        array_oid: Oid::new(2287),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Pseudo,
    },
    CoreType {
        oid: VOID,
        name: "void",
        array_oid: Oid::INVALID,
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Pseudo,
    },
    CoreType {
        oid: UUID,
        name: "uuid",
        array_oid: Oid::new(2951),
        typlen: 16,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: JSONB,
        name: "jsonb",
        array_oid: Oid::new(3807),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: PG_NODE_TREE,
        name: "pg_node_tree",
        array_oid: Oid::INVALID,
        typlen: -1,
        typbyval: false,
        category: TypeCategory::String,
    },
    CoreType {
        oid: XID8,
        name: "xid8",
        array_oid: Oid::new(271),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: ANY,
        name: "any",
        array_oid: Oid::INVALID,
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Pseudo,
    },
];

/// Populates `catalog` with the bootstrap rows of an empty cluster.
pub(crate) fn populate(catalog: &mut Catalog) -> Result<(), CatalogError> {
    add_roles(catalog)?;
    add_databases(catalog)?;
    add_namespaces(catalog)?;
    add_types(catalog)?;
    add_core_relations(catalog)?;
    add_bootstrap_dependencies(catalog)
}

fn add_roles(catalog: &mut Catalog) -> Result<(), CatalogError> {
    catalog.add_role(
        RoleEntry::new(BOOTSTRAP_SUPERUSER, "postgres")?
            .with_superuser(true)
            .with_login(true),
    )?;
    catalog.add_role(
        RoleEntry::new(PG_DATABASE_OWNER_ROLE, "pg_database_owner")?.with_inherit(false),
    )?;
    Ok(())
}

fn add_databases(catalog: &mut Catalog) -> Result<(), CatalogError> {
    catalog.add_database(
        DatabaseEntry::new(TEMPLATE1_DATABASE, "template1", BOOTSTRAP_SUPERUSER)?.as_template(),
    )?;
    catalog.add_database(
        DatabaseEntry::new(TEMPLATE0_DATABASE, "template0", BOOTSTRAP_SUPERUSER)?
            .as_template()
            .without_connections(),
    )?;
    catalog.add_database(DatabaseEntry::new(
        POSTGRES_DATABASE,
        "postgres",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    Ok(())
}

fn add_namespaces(catalog: &mut Catalog) -> Result<(), CatalogError> {
    catalog.add_namespace(Namespace::new(
        PG_CATALOG_NAMESPACE,
        "pg_catalog",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    catalog.add_namespace(Namespace::new(
        PG_TOAST_NAMESPACE,
        "pg_toast",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    catalog.add_namespace(Namespace::new(
        PUBLIC_NAMESPACE,
        "public",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    Ok(())
}

fn add_types(catalog: &mut Catalog) -> Result<(), CatalogError> {
    for core in CORE_TYPES {
        let entry = TypeEntry::new(
            core.oid,
            core.name,
            PG_CATALOG_NAMESPACE,
            core.typlen,
            core.typbyval,
            core.category,
        )?
        .with_array(core.array_oid);
        catalog.add_type(entry)?;
    }
    for core in CORE_TYPES {
        if core.array_oid.is_valid() {
            let name = core.name;
            let entry = TypeEntry::array(
                core.array_oid,
                format!("_{name}"),
                PG_CATALOG_NAMESPACE,
                core.oid,
            )?;
            catalog.add_type(entry)?;
        }
    }
    Ok(())
}

/// Builds the `pg_attribute` rows for a system relation from
/// `(name, type, not_null)` triples, numbering them from 1.
fn columns(specs: &[(&str, Oid, bool)]) -> Result<Vec<Attribute>, CatalogError> {
    let mut result = Vec::with_capacity(specs.len());
    for (index, (name, type_oid, not_null)) in specs.iter().enumerate() {
        let attnum = i16::try_from(index + 1).map_err(|_| {
            CatalogError::InvalidName("system relation has more than i16::MAX columns".into())
        })?;
        result.push(Attribute::new(*name, *type_oid, attnum)?.with_not_null(*not_null));
    }
    Ok(result)
}

/// Creates a schema-only system relation in `pg_catalog`.
fn system_relation(
    oid: Oid,
    name: &str,
    specs: &[(&str, Oid, bool)],
) -> Result<Relation, CatalogError> {
    let mut relation = Relation::new(
        oid,
        name,
        PG_CATALOG_NAMESPACE,
        RelKind::Table,
        BOOTSTRAP_SUPERUSER,
    )?;
    relation.options = RelationOptions::heap();
    relation.persistence = Persistence::Permanent;
    for attribute in columns(specs)? {
        relation.add_attribute(attribute)?;
    }
    Ok(relation)
}

fn add_core_relations(catalog: &mut Catalog) -> Result<(), CatalogError> {
    catalog.add_relation(system_relation(
        PG_TYPE_RELATION,
        "pg_type",
        &[
            ("oid", OID, true),
            ("typname", NAME, true),
            ("typnamespace", OID, true),
            ("typowner", OID, true),
            ("typlen", INT2, true),
            ("typbyval", BOOL, true),
            ("typtype", CHAR, true),
            ("typcategory", CHAR, true),
            ("typispreferred", BOOL, true),
            ("typisdefined", BOOL, true),
            ("typdelim", CHAR, true),
            ("typrelid", OID, true),
            ("typelem", OID, true),
            ("typarray", OID, true),
            ("typinput", OID, true),
            ("typoutput", OID, true),
            ("typreceive", OID, true),
            ("typsend", OID, true),
            ("typmodin", OID, true),
            ("typmodout", OID, true),
            ("typanalyze", OID, true),
            ("typalign", CHAR, true),
            ("typstorage", CHAR, true),
            ("typnotnull", BOOL, true),
            ("typbasetype", OID, true),
            ("typtypmod", INT4, true),
            ("typndims", INT4, true),
            ("typcollation", OID, true),
            ("typdefaultbin", PG_NODE_TREE, false),
            ("typdefault", TEXT, false),
            ("typacl", ACLITEM_ARRAY, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_ATTRIBUTE_RELATION,
        "pg_attribute",
        &[
            ("attrelid", OID, true),
            ("attname", NAME, true),
            ("atttypid", OID, true),
            ("attlen", INT2, true),
            ("attnum", INT2, true),
            ("atttypmod", INT4, true),
            ("attndims", INT4, true),
            ("attbyval", BOOL, true),
            ("attalign", CHAR, true),
            ("attstorage", CHAR, true),
            ("attcompression", CHAR, true),
            ("attnotnull", BOOL, true),
            ("atthasdef", BOOL, true),
            ("atthasmissing", BOOL, true),
            ("attidentity", CHAR, true),
            ("attgenerated", CHAR, true),
            ("attisdropped", BOOL, true),
            ("attislocal", BOOL, true),
            ("attinhcount", INT4, true),
            ("attcollation", OID, true),
            ("attstattarget", INT2, true),
            ("attacl", ACLITEM_ARRAY, false),
            ("attoptions", TEXT_ARRAY, false),
            ("attfdwoptions", TEXT_ARRAY, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_PROC_RELATION,
        "pg_proc",
        &[
            ("oid", OID, true),
            ("proname", NAME, true),
            ("pronamespace", OID, true),
            ("proowner", OID, true),
            ("prolang", OID, true),
            ("procost", FLOAT4, true),
            ("prorows", FLOAT4, true),
            ("provariadic", OID, true),
            ("prosupport", OID, true),
            ("prokind", CHAR, true),
            ("prosecdef", BOOL, true),
            ("proleakproof", BOOL, true),
            ("proisstrict", BOOL, true),
            ("proretset", BOOL, true),
            ("provolatile", CHAR, true),
            ("proparallel", CHAR, true),
            ("pronargs", INT2, true),
            ("pronargdefaults", INT2, true),
            ("prorettype", OID, true),
            ("proargtypes", OIDVECTOR, true),
            ("proallargtypes", OID_ARRAY, false),
            ("proargmodes", CHAR_ARRAY, false),
            ("proargnames", TEXT_ARRAY, false),
            ("proargdefaults", PG_NODE_TREE, false),
            ("protrftypes", OID_ARRAY, false),
            ("prosrc", TEXT, true),
            ("probin", TEXT, false),
            ("prosqlbody", PG_NODE_TREE, false),
            ("proconfig", TEXT_ARRAY, false),
            ("proacl", ACLITEM_ARRAY, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_CLASS_RELATION,
        "pg_class",
        &[
            ("oid", OID, true),
            ("relname", NAME, true),
            ("relnamespace", OID, true),
            ("reltype", OID, true),
            ("reloftype", OID, true),
            ("relowner", OID, true),
            ("relam", OID, true),
            ("relfilenode", OID, true),
            ("reltablespace", OID, true),
            ("relpages", INT4, true),
            ("reltuples", FLOAT4, true),
            ("relallvisible", INT4, true),
            ("reltoastrelid", OID, true),
            ("relhasindex", BOOL, true),
            ("relisshared", BOOL, true),
            ("relpersistence", CHAR, true),
            ("relkind", CHAR, true),
            ("relnatts", INT2, true),
            ("relchecks", INT2, true),
            ("relhasrules", BOOL, true),
            ("relhastriggers", BOOL, true),
            ("relhassubclass", BOOL, true),
            ("relrowsecurity", BOOL, true),
            ("relforcerowsecurity", BOOL, true),
            ("relispopulated", BOOL, true),
            ("relreplident", CHAR, true),
            ("relispartition", BOOL, true),
            ("relrewrite", OID, true),
            ("relfrozenxid", XID, true),
            ("relminmxid", XID, true),
            ("relacl", ACLITEM_ARRAY, false),
            ("reloptions", TEXT_ARRAY, false),
            ("relpartbound", PG_NODE_TREE, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_AUTHID_RELATION,
        "pg_authid",
        &[
            ("oid", OID, true),
            ("rolname", NAME, true),
            ("rolsuper", BOOL, true),
            ("rolinherit", BOOL, true),
            ("rolcreaterole", BOOL, true),
            ("rolcreatedb", BOOL, true),
            ("rolcanlogin", BOOL, true),
            ("rolreplication", BOOL, true),
            ("rolbypassrls", BOOL, true),
            ("rolconnlimit", INT4, true),
            ("rolpassword", TEXT, false),
            ("rolvaliduntil", TIMESTAMPTZ, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_DATABASE_RELATION,
        "pg_database",
        &[
            ("oid", OID, true),
            ("datname", NAME, true),
            ("datdba", OID, true),
            ("encoding", INT4, true),
            ("datlocprovider", CHAR, true),
            ("datistemplate", BOOL, true),
            ("datallowconn", BOOL, true),
            ("dathasloginevt", BOOL, true),
            ("datconnlimit", INT4, true),
            ("datfrozenxid", XID, true),
            ("datminmxid", XID, true),
            ("dattablespace", OID, true),
            ("datcollate", TEXT, true),
            ("datctype", TEXT, true),
            ("datlocale", TEXT, false),
            ("daticurules", TEXT, false),
            ("datcollversion", TEXT, false),
            ("datacl", ACLITEM_ARRAY, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_AM_RELATION,
        "pg_am",
        &[
            ("oid", OID, true),
            ("amname", NAME, true),
            ("amhandler", OID, true),
            ("amtype", CHAR, true),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_CONSTRAINT_RELATION,
        "pg_constraint",
        &[
            ("oid", OID, true),
            ("conname", NAME, true),
            ("connamespace", OID, true),
            ("contype", CHAR, true),
            ("condeferrable", BOOL, true),
            ("condeferred", BOOL, true),
            ("conenforced", BOOL, true),
            ("convalidated", BOOL, true),
            ("conrelid", OID, true),
            ("contypid", OID, true),
            ("conindid", OID, true),
            ("conparentid", OID, true),
            ("confrelid", OID, true),
            ("confupdtype", CHAR, true),
            ("confdeltype", CHAR, true),
            ("confmatchtype", CHAR, true),
            ("conislocal", BOOL, true),
            ("coninhcount", INT4, true),
            ("connoinherit", BOOL, true),
            ("conperiod", BOOL, true),
            ("conkey", INT2_ARRAY, false),
            ("confkey", INT2_ARRAY, false),
            ("conpfeqop", OID_ARRAY, false),
            ("conppeqop", OID_ARRAY, false),
            ("conffeqop", OID_ARRAY, false),
            ("confexclop", OID_ARRAY, false),
            ("confdelsetcols", INT2_ARRAY, false),
            ("conexclop", OID_ARRAY, false),
            ("conbin", PG_NODE_TREE, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_DEPEND_RELATION,
        "pg_depend",
        &[
            ("classid", OID, true),
            ("objid", OID, true),
            ("objsubid", INT4, true),
            ("refclassid", OID, true),
            ("refobjid", OID, true),
            ("refobjsubid", INT4, true),
            ("deptype", CHAR, true),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_INDEX_RELATION,
        "pg_index",
        &[
            ("indexrelid", OID, true),
            ("indrelid", OID, true),
            ("indnatts", INT2, true),
            ("indnkeyatts", INT2, true),
            ("indisunique", BOOL, true),
            ("indnullsnotdistinct", BOOL, true),
            ("indisprimary", BOOL, true),
            ("indisexclusion", BOOL, true),
            ("indimmediate", BOOL, true),
            ("indisclustered", BOOL, true),
            ("indisvalid", BOOL, true),
            ("indcheckxmin", BOOL, true),
            ("indisready", BOOL, true),
            ("indislive", BOOL, true),
            ("indisreplident", BOOL, true),
            ("indkey", INT2VECTOR, true),
            ("indcollation", OIDVECTOR, true),
            ("indclass", OIDVECTOR, true),
            ("indoption", INT2VECTOR, true),
            ("indexprs", PG_NODE_TREE, false),
            ("indpred", PG_NODE_TREE, false),
        ],
    )?)?;
    catalog.add_relation(system_relation(
        PG_NAMESPACE_RELATION,
        "pg_namespace",
        &[
            ("oid", OID, true),
            ("nspname", NAME, true),
            ("nspowner", OID, true),
            ("nspacl", ACLITEM_ARRAY, false),
        ],
    )?)?;
    Ok(())
}

/// Records the `pg_depend` rows that tie bootstrap objects together.
///
/// Every system relation and type depends on the `pg_catalog` namespace it
/// lives in.
fn add_bootstrap_dependencies(catalog: &mut Catalog) -> Result<(), CatalogError> {
    let catalog_namespace = ObjectAddress::new(PG_NAMESPACE_RELATION, PG_CATALOG_NAMESPACE);
    let relation_oids: Vec<Oid> = catalog.relations().map(|relation| relation.oid).collect();
    for oid in relation_oids {
        catalog.add_dependency(Dependency::new(
            ObjectAddress::new(PG_CLASS_RELATION, oid),
            catalog_namespace,
            DependencyKind::Normal,
        ))?;
    }
    let type_oids: Vec<Oid> = catalog.types().map(|entry| entry.oid).collect();
    for oid in type_oids {
        catalog.add_dependency(Dependency::new(
            ObjectAddress::new(PG_TYPE_RELATION, oid),
            catalog_namespace,
            DependencyKind::Normal,
        ))?;
    }
    Ok(())
}
