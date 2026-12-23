//! Bootstrap definitions for an empty cluster.
//!
//! These are the Rust equivalent of PostgreSQL's `postgres.bki`: the fixed
//! catalog entries of a fresh cluster. The system relation schemas come from
//! [`crate::system::SYSTEM_RELATIONS`], so the in-memory definitions and the
//! heap rows written by [`crate::CatalogStore`] always agree.

use rusty_types::Datum;
use rusty_types::oid as pg;

use crate::acl::Acl;
use crate::catalog::Catalog;
use crate::database::DatabaseEntry;
use crate::depend::{Dependency, DependencyKind, ObjectAddress};
use crate::error::CatalogError;
use crate::index::IndexEntry;
use crate::namespace::Namespace;
use crate::oid::{
    BOOTSTRAP_SUPERUSER, BTREE_AM, INFORMATION_SCHEMA_NAMESPACE, OID_ACLITEM, OID_ANY, OID_BPCHAR,
    OID_CID, OID_INT2VECTOR, OID_OIDVECTOR, OID_PG_NODE_TREE, OID_RECORD, OID_TEXT_ARRAY,
    OID_UNKNOWN, OID_VARCHAR, OID_VOID, OID_XID, OID_XID8, Oid, PG_CATALOG_NAMESPACE,
    PG_CLASS_RELATION, PG_DATABASE_OWNER_ROLE, PG_DATABASE_RELATION, PG_LANGUAGE_RELATION,
    PG_NAMESPACE_RELATION, PG_SHDESCRIPTION_RELATION, PG_TABLESPACE_RELATION, PG_TOAST_NAMESPACE,
    PG_TYPE_RELATION, POSTGRES_DATABASE, PUBLIC_NAMESPACE, TEMPLATE0_DATABASE, TEMPLATE1_DATABASE,
};
use crate::relation::{Attribute, Persistence, RelKind, Relation, RelationOptions};
use crate::role::{AuthMemberEntry, RoleEntry};
use crate::system::{AuxRow, SYSTEM_INDEXES, SYSTEM_RELATIONS, oid_datum};
use crate::type_entry::{TypeCategory, TypeEntry};

// Type OIDs used by the core type table. Values that `rusty_types` already
// defines are taken from it so there is a single source of truth.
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
const PG_NODE_TREE: Oid = OID_PG_NODE_TREE;
const XID8: Oid = OID_XID8;
const ANY: Oid = OID_ANY;
const TEXT_ARRAY: Oid = OID_TEXT_ARRAY;

/// A core type and its array type.
struct CoreType {
    oid: Oid,
    name: &'static str,
    array_oid: Oid,
    typlen: i16,
    typbyval: bool,
    category: TypeCategory,
}

/// The `pg_type` entries created by bootstrap.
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
        array_oid: Oid::new(1002),
        typlen: 1,
        typbyval: true,
        category: TypeCategory::Internal,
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
        array_oid: Oid::new(1005),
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
        array_oid: Oid::new(1028),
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
        array_oid: Oid::new(1034),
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
        category: TypeCategory::User,
    },
    CoreType {
        oid: ANY,
        name: "any",
        array_oid: Oid::INVALID,
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Pseudo,
    },
    CoreType {
        oid: Oid::new(24),
        name: "regproc",
        array_oid: Oid::new(1008),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(27),
        name: "tid",
        array_oid: Oid::new(1010),
        typlen: 6,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(142),
        name: "xml",
        array_oid: Oid::new(143),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(600),
        name: "point",
        array_oid: Oid::new(1017),
        typlen: 16,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(601),
        name: "lseg",
        array_oid: Oid::new(1018),
        typlen: 32,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(602),
        name: "path",
        array_oid: Oid::new(1019),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(603),
        name: "box",
        array_oid: Oid::new(1020),
        typlen: 32,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(604),
        name: "polygon",
        array_oid: Oid::new(1027),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(628),
        name: "line",
        array_oid: Oid::new(629),
        typlen: 24,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(650),
        name: "cidr",
        array_oid: Oid::new(651),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Network,
    },
    CoreType {
        oid: Oid::new(718),
        name: "circle",
        array_oid: Oid::new(719),
        typlen: 24,
        typbyval: false,
        category: TypeCategory::Geometric,
    },
    CoreType {
        oid: Oid::new(774),
        name: "macaddr8",
        array_oid: Oid::new(775),
        typlen: 8,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(790),
        name: "money",
        array_oid: Oid::new(791),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(829),
        name: "macaddr",
        array_oid: Oid::new(1040),
        typlen: 6,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(869),
        name: "inet",
        array_oid: Oid::new(1041),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Network,
    },
    CoreType {
        oid: Oid::new(1560),
        name: "bit",
        array_oid: Oid::new(1561),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::BitString,
    },
    CoreType {
        oid: Oid::new(1562),
        name: "varbit",
        array_oid: Oid::new(1563),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::BitString,
    },
    CoreType {
        oid: Oid::new(2205),
        name: "regclass",
        array_oid: Oid::new(2210),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(2206),
        name: "regtype",
        array_oid: Oid::new(2211),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(3220),
        name: "pg_lsn",
        array_oid: Oid::new(3221),
        typlen: 8,
        typbyval: true,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(3614),
        name: "tsvector",
        array_oid: Oid::new(3643),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(3615),
        name: "tsquery",
        array_oid: Oid::new(3645),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(3904),
        name: "int4range",
        array_oid: Oid::new(3905),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(3906),
        name: "numrange",
        array_oid: Oid::new(3907),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(3908),
        name: "tsrange",
        array_oid: Oid::new(3909),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(3910),
        name: "tstzrange",
        array_oid: Oid::new(3911),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(3912),
        name: "daterange",
        array_oid: Oid::new(3913),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(3926),
        name: "int8range",
        array_oid: Oid::new(3927),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4072),
        name: "jsonpath",
        array_oid: Oid::new(4073),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::User,
    },
    CoreType {
        oid: Oid::new(4089),
        name: "regnamespace",
        array_oid: Oid::new(4090),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(4096),
        name: "regrole",
        array_oid: Oid::new(4097),
        typlen: 4,
        typbyval: true,
        category: TypeCategory::Numeric,
    },
    CoreType {
        oid: Oid::new(4451),
        name: "int4multirange",
        array_oid: Oid::new(6150),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4532),
        name: "nummultirange",
        array_oid: Oid::new(6151),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4533),
        name: "tsmultirange",
        array_oid: Oid::new(6152),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4534),
        name: "tstzmultirange",
        array_oid: Oid::new(6153),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4535),
        name: "datemultirange",
        array_oid: Oid::new(6155),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
    CoreType {
        oid: Oid::new(4536),
        name: "int8multirange",
        array_oid: Oid::new(6157),
        typlen: -1,
        typbyval: false,
        category: TypeCategory::Range,
    },
];

/// Populates `catalog` with the bootstrap entries of an empty cluster.
pub(crate) fn populate(catalog: &mut Catalog) -> Result<(), CatalogError> {
    add_roles(catalog)?;
    add_role_memberships(catalog)?;
    add_databases(catalog)?;
    add_namespaces(catalog)?;
    add_types(catalog)?;
    add_core_relations(catalog)?;
    add_system_indexes(catalog)?;
    add_shared_catalog_rows(catalog)?;
    add_bootstrap_dependencies(catalog)
}

/// The predefined roles PostgreSQL creates, with their OIDs and names.
///
/// They carry no login right and inherit memberships; only `pg_monitor` is
/// given memberships by bootstrap (see [`ROLE_MEMBERSHIPS`]).
const PREDEFINED_ROLES: &[(Oid, &str)] = &[
    (Oid::new(3373), "pg_monitor"),
    (Oid::new(3374), "pg_read_all_settings"),
    (Oid::new(3375), "pg_read_all_stats"),
    (Oid::new(3377), "pg_stat_scan_tables"),
    (Oid::new(4200), "pg_signal_backend"),
    (Oid::new(4544), "pg_checkpoint"),
    (Oid::new(4550), "pg_use_reserved_connections"),
    (Oid::new(4569), "pg_read_server_files"),
    (Oid::new(4570), "pg_write_server_files"),
    (Oid::new(4571), "pg_execute_server_program"),
    (Oid::new(6181), "pg_read_all_data"),
    (Oid::new(6182), "pg_write_all_data"),
    (Oid::new(6304), "pg_create_subscription"),
    (Oid::new(6337), "pg_maintain"),
    (Oid::new(6392), "pg_signal_autovacuum_worker"),
];

/// Bootstrap `pg_auth_members` rows: `(oid, role, member)`.
///
/// `pg_monitor` is a member of the read-only monitoring roles so that
/// granting it is enough for monitoring clients.
const ROLE_MEMBERSHIPS: &[(Oid, Oid, Oid)] = &[
    (Oid::new(10_308), Oid::new(3374), Oid::new(3373)),
    (Oid::new(10_309), Oid::new(3375), Oid::new(3373)),
    (Oid::new(10_310), Oid::new(3377), Oid::new(3373)),
];

fn add_roles(catalog: &mut Catalog) -> Result<(), CatalogError> {
    catalog.add_role(
        RoleEntry::new(BOOTSTRAP_SUPERUSER, "postgres")?
            .with_superuser(true)
            .with_login(true),
    )?;
    for (oid, name) in PREDEFINED_ROLES {
        catalog.add_role(RoleEntry::new(*oid, *name)?)?;
    }
    catalog.add_role(
        RoleEntry::new(PG_DATABASE_OWNER_ROLE, "pg_database_owner")?.with_inherit(false),
    )?;
    Ok(())
}

fn add_role_memberships(catalog: &mut Catalog) -> Result<(), CatalogError> {
    for (oid, role, member) in ROLE_MEMBERSHIPS {
        catalog.add_auth_member(AuthMemberEntry::new(
            *oid,
            *role,
            *member,
            BOOTSTRAP_SUPERUSER,
        ))?;
    }
    Ok(())
}

fn add_databases(catalog: &mut Catalog) -> Result<(), CatalogError> {
    let template_acl = Acl::parse("{=c/10,10=CTc/10}")?;
    catalog.add_database(
        DatabaseEntry::new(TEMPLATE1_DATABASE, "template1", BOOTSTRAP_SUPERUSER)?
            .as_template()
            .with_acl(template_acl.clone()),
    )?;
    catalog.add_database(
        DatabaseEntry::new(TEMPLATE0_DATABASE, "template0", BOOTSTRAP_SUPERUSER)?
            .as_template()
            .without_connections()
            .with_acl(template_acl),
    )?;
    catalog.add_database(DatabaseEntry::new(
        POSTGRES_DATABASE,
        "postgres",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    Ok(())
}

fn add_namespaces(catalog: &mut Catalog) -> Result<(), CatalogError> {
    let catalog_acl = Acl::parse("{10=UC/10,=U/10}")?;
    catalog.add_namespace(
        Namespace::new(PG_CATALOG_NAMESPACE, "pg_catalog", BOOTSTRAP_SUPERUSER)?
            .with_acl(catalog_acl.clone()),
    )?;
    catalog.add_namespace(Namespace::new(
        PG_TOAST_NAMESPACE,
        "pg_toast",
        BOOTSTRAP_SUPERUSER,
    )?)?;
    let public_acl = Acl::parse("{6171=UC/6171,=U/6171}")?;
    catalog.add_namespace(
        Namespace::new(PUBLIC_NAMESPACE, "public", PG_DATABASE_OWNER_ROLE)?.with_acl(public_acl),
    )?;
    catalog.add_namespace(
        Namespace::new(
            INFORMATION_SCHEMA_NAMESPACE,
            "information_schema",
            BOOTSTRAP_SUPERUSER,
        )?
        .with_acl(catalog_acl),
    )?;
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

fn add_core_relations(catalog: &mut Catalog) -> Result<(), CatalogError> {
    for definition in SYSTEM_RELATIONS {
        let mut relation = Relation::new(
            definition.oid,
            definition.name,
            PG_CATALOG_NAMESPACE,
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )?;
        relation.options = RelationOptions::heap();
        relation.persistence = Persistence::Permanent;
        for (index, column) in definition.columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).map_err(|_| {
                CatalogError::InvalidName("system relation has too many columns".into())
            })?;
            relation.add_attribute(
                Attribute::new(column.name, column.type_oid, attnum)?
                    .with_not_null(column.not_null),
            )?;
        }
        catalog.add_relation(relation)?;
    }
    Ok(())
}

fn add_system_indexes(catalog: &mut Catalog) -> Result<(), CatalogError> {
    for index in SYSTEM_INDEXES {
        let relation = catalog.relation_by_oid(index.relation)?;
        let mut columns = Vec::with_capacity(index.columns.len());
        for column in index.columns {
            columns.push(relation.attribute(column)?.attnum);
        }
        let entry = IndexEntry::new(
            index.oid,
            index.name,
            PG_CATALOG_NAMESPACE,
            index.relation,
            BTREE_AM,
        )?
        .with_unique(index.unique)
        .with_columns(columns)
        .with_valid(true);
        catalog.add_index(entry)?;
    }
    Ok(())
}

/// Writes the rows of catalog relations that have no typed entry: tablespaces,
/// languages and shared descriptions.
///
/// The values mirror a fresh PostgreSQL 18 cluster: `pg_default` and
/// `pg_global`, the four built-in languages (`plpgsql` included) and the
/// initial database descriptions.
fn add_shared_catalog_rows(catalog: &mut Catalog) -> Result<(), CatalogError> {
    for (oid, name) in [(1663, "pg_default"), (1664, "pg_global")] {
        catalog.add_aux_row(AuxRow::new(
            PG_TABLESPACE_RELATION,
            vec![
                oid_datum(Oid::new(oid)),
                Datum::Text(name.to_owned()),
                oid_datum(BOOTSTRAP_SUPERUSER),
                Datum::Null,
                Datum::Null,
            ],
        )?)?;
    }

    let languages = [
        (
            12,
            "internal",
            false,
            false,
            Oid::INVALID,
            Oid::INVALID,
            Oid::new(2246),
        ),
        (
            13,
            "c",
            false,
            false,
            Oid::INVALID,
            Oid::INVALID,
            Oid::new(2247),
        ),
        (
            14,
            "sql",
            false,
            true,
            Oid::INVALID,
            Oid::INVALID,
            Oid::new(2248),
        ),
        (
            13_647,
            "plpgsql",
            true,
            true,
            Oid::new(13_644),
            Oid::new(13_645),
            Oid::new(13_646),
        ),
    ];
    for (oid, name, is_procedural, trusted, call_handler, inline_handler, validator) in languages {
        catalog.add_aux_row(AuxRow::new(
            PG_LANGUAGE_RELATION,
            vec![
                oid_datum(Oid::new(oid)),
                Datum::Text(name.to_owned()),
                Datum::Bool(is_procedural),
                Datum::Bool(trusted),
                oid_datum(call_handler),
                oid_datum(inline_handler),
                oid_datum(validator),
                Datum::Null,
            ],
        )?)?;
    }

    for (database, description) in [
        (TEMPLATE1_DATABASE, "default template for new databases"),
        (TEMPLATE0_DATABASE, "unmodifiable empty database"),
        (
            POSTGRES_DATABASE,
            "default administrative connection database",
        ),
    ] {
        catalog.add_aux_row(AuxRow::new(
            PG_SHDESCRIPTION_RELATION,
            vec![
                oid_datum(database),
                oid_datum(PG_DATABASE_RELATION),
                Datum::Text(description.to_owned()),
            ],
        )?)?;
    }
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
