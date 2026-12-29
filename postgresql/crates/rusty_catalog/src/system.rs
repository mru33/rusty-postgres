//! System catalog relation schemas and row encoding.
//!
//! Each system relation is a heap table whose attribute schema mirrors the
//! fields of the corresponding in-memory entry. Rows are plain [`Datum`]
//! vectors, encoded and decoded by [`CatalogRow`]. Auxiliary catalogs whose
//! columns are not modelled by a dedicated Rust type use [`AuxRow`].
//!
//! Scalar encodings:
//!
//! * OIDs and other `u32` fields are stored as `int4` bit patterns.
//! * Enum-like fields (`relkind`, `relpersistence`, `typcategory`, `prokind`,
//!   `provolatile`, `contype`, `deptype`) are single-character `text`.
//! * OID lists are space-separated decimal numbers in `text`.
//! * Attribute-number lists are space-separated decimal numbers in `text`.
//! * String lists are joined with the ASCII unit separator (`U+001F`).
//! * ACLs use the `aclitem[]` text form with numeric role OIDs, or SQL NULL
//!   for the owner-only default.

use std::collections::BTreeMap;

use rusty_types::Datum;

use crate::acl::Acl;
use crate::constraint::{ConstraintEntry, ConstraintKind, ForeignKeyAction};
use crate::database::DatabaseEntry;
use crate::depend::{Dependency, DependencyKind, ObjectAddress};
use crate::error::CatalogError;
use crate::function::{FunctionEntry, FunctionKind, Volatility};
use crate::index::IndexEntry;
use crate::namespace::Namespace;
use crate::oid::{
    Oid, PG_AM_RELATION, PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTH_MEMBERS_RELATION,
    PG_AUTHID_RELATION, PG_CLASS_RELATION, PG_COLLATION_RELATION, PG_CONSTRAINT_RELATION,
    PG_DATABASE_RELATION, PG_DEPEND_RELATION, PG_DESCRIPTION_RELATION, PG_ENUM_RELATION,
    PG_EXTENSION_RELATION, PG_INDEX_RELATION, PG_INHERITS_RELATION, PG_LANGUAGE_RELATION,
    PG_NAMESPACE_RELATION, PG_PARTITIONED_TABLE_RELATION, PG_POLICY_RELATION, PG_PROC_RELATION,
    PG_PUBLICATION_NAMESPACE_RELATION, PG_PUBLICATION_REL_RELATION, PG_PUBLICATION_RELATION,
    PG_REWRITE_RELATION, PG_SHDEPEND_RELATION, PG_SHDESCRIPTION_RELATION, PG_STATISTIC_RELATION,
    PG_SUBSCRIPTION_REL_RELATION, PG_SUBSCRIPTION_RELATION, PG_TABLESPACE_RELATION,
    PG_TRIGGER_RELATION, PG_TYPE_RELATION,
};
use crate::relation::{Attribute, Persistence, RelKind, Relation, RelationOptions};
use crate::role::{AuthMemberEntry, RoleEntry};
use crate::type_entry::{TypeCategory, TypeEntry};

// Type OIDs used by the system relation schemas.
const BOOL: Oid = Oid::new(rusty_types::oid::OID_BOOL);
const BYTEA: Oid = Oid::new(rusty_types::oid::OID_BYTEA);
const CHAR: Oid = Oid::new(rusty_types::oid::OID_CHAR);
const INT2: Oid = Oid::new(rusty_types::oid::OID_INT2);
const INT4: Oid = Oid::new(rusty_types::oid::OID_INT4);
const NAME: Oid = Oid::new(rusty_types::oid::OID_NAME);
const TEXT: Oid = Oid::new(rusty_types::oid::OID_TEXT);
const OID: Oid = Oid::new(rusty_types::oid::OID_OID);
const OID_ARRAY: Oid = Oid::new(rusty_types::oid::OID_OID_ARRAY);
const TEXT_ARRAY: Oid = Oid::new(rusty_types::oid::OID_TEXT_ARRAY);
const FLOAT4: Oid = Oid::new(rusty_types::oid::OID_FLOAT4);
const PG_LSN: Oid = Oid::new(rusty_types::oid::OID_PG_LSN);

/// One attribute of a system relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemColumn {
    /// Attribute name (`pg_attribute.attname`).
    pub name: &'static str,
    /// Attribute type OID (`pg_attribute.atttypid`).
    pub type_oid: Oid,
    /// Whether the attribute is declared `NOT NULL`.
    pub not_null: bool,
}

const fn col(name: &'static str, type_oid: Oid, not_null: bool) -> SystemColumn {
    SystemColumn {
        name,
        type_oid,
        not_null,
    }
}

/// The definition of one heap-backed system relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRelation {
    /// Relation OID, also the name of its heap file.
    pub oid: Oid,
    /// Relation name.
    pub name: &'static str,
    /// Attribute schema, in attribute-number order.
    pub columns: &'static [SystemColumn],
}

/// Every heap-backed system relation, in OID order.
pub const SYSTEM_RELATIONS: &[SystemRelation] = &[
    SystemRelation {
        oid: PG_TABLESPACE_RELATION,
        name: "pg_tablespace",
        columns: &[
            col("oid", OID, true),
            col("spcname", NAME, true),
            col("spcowner", OID, true),
            col("spcacl", Oid::new(1034), false),
            col("spcoptions", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_SHDEPEND_RELATION,
        name: "pg_shdepend",
        columns: &[
            col("dbid", OID, true),
            col("classid", OID, true),
            col("objid", OID, true),
            col("objsubid", INT4, true),
            col("refclassid", OID, true),
            col("refobjid", OID, true),
            col("deptype", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_TYPE_RELATION,
        name: "pg_type",
        columns: &[
            col("oid", OID, true),
            col("typname", NAME, true),
            col("typnamespace", OID, true),
            col("typlen", INT2, true),
            col("typbyval", BOOL, true),
            col("typcategory", CHAR, true),
            col("typarray", OID, true),
            col("typelem", OID, true),
        ],
    },
    SystemRelation {
        oid: PG_ATTRIBUTE_RELATION,
        name: "pg_attribute",
        columns: &[
            col("attrelid", OID, true),
            col("attname", NAME, true),
            col("atttypid", OID, true),
            col("attnum", INT2, true),
            col("atttypmod", INT4, true),
            col("attnotnull", BOOL, true),
            col("attisdropped", BOOL, true),
            col("attacl", Oid::new(1034), false),
            col("attlen", INT2, true),
            col("atthasdef", BOOL, true),
            col("attidentity", CHAR, true),
            col("attgenerated", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_PROC_RELATION,
        name: "pg_proc",
        columns: &[
            col("oid", OID, true),
            col("proname", NAME, true),
            col("pronamespace", OID, true),
            col("proowner", OID, true),
            col("prorettype", OID, true),
            col("proargtypes", TEXT, true),
            col("prosrc", TEXT, true),
            col("prokind", CHAR, true),
            col("provolatile", CHAR, true),
            col("proisstrict", BOOL, true),
            col("proacl", Oid::new(1034), false),
            col("prosecdef", BOOL, true),
            col("proleakproof", BOOL, true),
            col("proretset", BOOL, true),
            col("procost", FLOAT4, true),
            col("prorows", FLOAT4, true),
            col("proconfig", TEXT_ARRAY, false),
            col("proparallel", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_CLASS_RELATION,
        name: "pg_class",
        columns: &[
            col("oid", OID, true),
            col("relname", NAME, true),
            col("relnamespace", OID, true),
            col("relkind", CHAR, true),
            col("relowner", OID, true),
            col("relam", OID, true),
            col("relfilenode", OID, true),
            col("relpersistence", CHAR, true),
            col("relnatts", INT2, true),
            col("relacl", Oid::new(1034), false),
            col("relhassubclass", BOOL, true),
            col("relispartition", BOOL, true),
            col("relpartbound", TEXT, false),
            col("relrowsecurity", BOOL, true),
            col("relforcerowsecurity", BOOL, true),
            col("relpages", INT4, true),
            col("reltuples", FLOAT4, true),
            col("relallvisible", INT4, true),
            col("relallfrozen", INT4, true),
        ],
    },
    SystemRelation {
        oid: PG_AUTHID_RELATION,
        name: "pg_authid",
        columns: &[
            col("oid", OID, true),
            col("rolname", NAME, true),
            col("rolsuper", BOOL, true),
            col("rolinherit", BOOL, true),
            col("rolcreaterole", BOOL, true),
            col("rolcreatedb", BOOL, true),
            col("rolcanlogin", BOOL, true),
            col("rolreplication", BOOL, true),
            col("rolbypassrls", BOOL, true),
            col("rolconnlimit", INT4, true),
            col("rolpassword", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_AUTH_MEMBERS_RELATION,
        name: "pg_auth_members",
        columns: &[
            col("oid", OID, true),
            col("roleid", OID, true),
            col("member", OID, true),
            col("grantor", OID, true),
            col("admin_option", BOOL, true),
            col("inherit_option", BOOL, true),
            col("set_option", BOOL, true),
        ],
    },
    SystemRelation {
        oid: PG_DATABASE_RELATION,
        name: "pg_database",
        columns: &[
            col("oid", OID, true),
            col("datname", NAME, true),
            col("datdba", OID, true),
            col("encoding", INT4, true),
            col("datallowconn", BOOL, true),
            col("datistemplate", BOOL, true),
            col("datacl", Oid::new(1034), false),
        ],
    },
    SystemRelation {
        oid: PG_SHDESCRIPTION_RELATION,
        name: "pg_shdescription",
        columns: &[
            col("objoid", OID, true),
            col("classoid", OID, true),
            col("description", TEXT, true),
        ],
    },
    SystemRelation {
        oid: PG_AM_RELATION,
        name: "pg_am",
        columns: &[
            col("oid", OID, true),
            col("amname", NAME, true),
            col("amhandler", OID, true),
            col("amtype", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_ATTRDEF_RELATION,
        name: "pg_attrdef",
        columns: &[
            col("oid", OID, true),
            col("adrelid", OID, true),
            col("adnum", INT2, true),
            col("adbin", TEXT, true),
        ],
    },
    SystemRelation {
        oid: PG_CONSTRAINT_RELATION,
        name: "pg_constraint",
        columns: &[
            col("oid", OID, true),
            col("conname", NAME, true),
            col("connamespace", OID, true),
            col("conrelid", OID, true),
            col("contype", CHAR, true),
            col("conkey", TEXT, false),
            col("consrc", TEXT, false),
            col("conindid", OID, true),
            col("confrelid", OID, true),
            col("confkey", TEXT, false),
            col("confdeltype", CHAR, true),
            col("confupdtype", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_DEPEND_RELATION,
        name: "pg_depend",
        columns: &[
            col("classid", OID, true),
            col("objid", OID, true),
            col("objsubid", INT4, true),
            col("refclassid", OID, true),
            col("refobjid", OID, true),
            col("refobjsubid", INT4, true),
            col("deptype", CHAR, true),
        ],
    },
    SystemRelation {
        oid: PG_DESCRIPTION_RELATION,
        name: "pg_description",
        columns: &[
            col("objoid", OID, true),
            col("classoid", OID, true),
            col("objsubid", INT4, true),
            col("description", TEXT, true),
        ],
    },
    SystemRelation {
        oid: PG_INDEX_RELATION,
        name: "pg_index",
        columns: &[
            col("indexrelid", OID, true),
            col("indexname", NAME, true),
            col("indexnamespace", OID, true),
            col("indrelid", OID, true),
            col("indam", OID, true),
            col("indisunique", BOOL, true),
            col("indisprimary", BOOL, true),
            col("indkey", TEXT, false),
            col("indexprs", TEXT, false),
            col("indpred", TEXT, false),
            col("indisclustered", BOOL, true),
            col("indisvalid", BOOL, true),
        ],
    },
    SystemRelation {
        oid: PG_INHERITS_RELATION,
        name: "pg_inherits",
        columns: &[
            col("inhrelid", OID, true),
            col("inhparent", OID, true),
            col("inhseqno", INT4, true),
        ],
    },
    SystemRelation {
        oid: PG_LANGUAGE_RELATION,
        name: "pg_language",
        columns: &[
            col("oid", OID, true),
            col("lanname", NAME, true),
            col("lanispl", BOOL, true),
            col("lanpltrusted", BOOL, true),
            col("lanplcallfoid", OID, true),
            col("laninline", OID, true),
            col("lanvalidator", OID, true),
            col("lanacl", Oid::new(1034), false),
        ],
    },
    SystemRelation {
        oid: PG_NAMESPACE_RELATION,
        name: "pg_namespace",
        columns: &[
            col("oid", OID, true),
            col("nspname", NAME, true),
            col("nspowner", OID, true),
            col("nspacl", Oid::new(1034), false),
        ],
    },
    SystemRelation {
        oid: PG_REWRITE_RELATION,
        name: "pg_rewrite",
        columns: &[
            col("oid", OID, true),
            col("rulename", NAME, true),
            col("ev_class", OID, true),
            col("ev_type", CHAR, true),
            col("ev_enabled", CHAR, true),
            col("is_instead", BOOL, true),
            col("ev_qual", TEXT, false),
            col("ev_action", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_STATISTIC_RELATION,
        name: "pg_statistic",
        columns: &[
            col("starelid", OID, true),
            col("staattnum", INT2, true),
            col("stainherit", BOOL, true),
            col("stanullfrac", FLOAT4, true),
            col("stawidth", INT4, true),
            col("stadistinct", FLOAT4, true),
            col("stakind1", INT2, true),
            col("stakind2", INT2, true),
            col("stanumbers1", TEXT, false),
            col("stavalues1", TEXT, false),
            col("stanumbers2", TEXT, false),
            col("stavalues2", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_TRIGGER_RELATION,
        name: "pg_trigger",
        columns: &[
            col("oid", OID, true),
            col("tgrelid", OID, true),
            col("tgname", NAME, true),
            col("tgfoid", OID, true),
            col("tgtype", INT2, true),
            col("tgenabled", CHAR, true),
            col("tgisinternal", BOOL, true),
            col("tgconstraint", OID, true),
            col("tgdeferrable", BOOL, true),
            col("tginitdeferred", BOOL, true),
            col("tgargs", BYTEA, false),
        ],
    },
    SystemRelation {
        oid: PG_EXTENSION_RELATION,
        name: "pg_extension",
        columns: &[
            col("oid", OID, true),
            col("extname", NAME, true),
            col("extowner", OID, true),
            col("extnamespace", OID, true),
            col("extrelocatable", BOOL, true),
            col("extversion", TEXT, true),
            col("extconfig", OID_ARRAY, false),
            col("extcondition", TEXT_ARRAY, false),
        ],
    },
    SystemRelation {
        oid: PG_POLICY_RELATION,
        name: "pg_policy",
        columns: &[
            col("oid", OID, true),
            col("polname", NAME, true),
            col("polrelid", OID, true),
            col("polcmd", CHAR, true),
            col("polpermissive", BOOL, true),
            col("polroles", TEXT, true),
            col("polqual", TEXT, false),
            col("polwithcheck", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_PARTITIONED_TABLE_RELATION,
        name: "pg_partitioned_table",
        columns: &[
            col("partrelid", OID, true),
            col("partstrat", CHAR, true),
            col("partnatts", INT2, true),
            col("partdefid", OID, true),
            col("partattrs", TEXT, true),
            col("partclass", TEXT, true),
            col("partcollation", TEXT, true),
            col("partexprs", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_COLLATION_RELATION,
        name: "pg_collation",
        columns: &[
            col("oid", OID, true),
            col("collname", NAME, true),
            col("collnamespace", OID, true),
            col("collowner", OID, true),
            col("collprovider", CHAR, true),
            col("collisdeterministic", BOOL, true),
            col("collencoding", INT4, true),
            col("collcollate", TEXT, false),
            col("collctype", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_ENUM_RELATION,
        name: "pg_enum",
        columns: &[
            col("oid", OID, true),
            col("enumtypid", OID, true),
            col("enumsortorder", FLOAT4, true),
            col("enumlabel", NAME, true),
        ],
    },
    SystemRelation {
        oid: PG_SUBSCRIPTION_RELATION,
        name: "pg_subscription",
        columns: &[
            col("oid", OID, true),
            col("subdbid", OID, true),
            col("subskiplsn", PG_LSN, false),
            col("subname", NAME, true),
            col("subowner", OID, true),
            col("subenabled", BOOL, true),
            col("subbinary", BOOL, false),
            col("substream", CHAR, false),
            col("subtwophasestate", CHAR, false),
            col("subdisableonerr", BOOL, false),
            col("subpasswordrequired", BOOL, false),
            col("subrunasowner", BOOL, false),
            col("subfailover", BOOL, false),
            col("subconninfo", TEXT, true),
            col("subslotname", NAME, false),
            col("subsynccommit", TEXT, true),
            col("subpublications", TEXT, true),
            col("suborigin", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_PUBLICATION_RELATION,
        name: "pg_publication",
        columns: &[
            col("oid", OID, true),
            col("pubname", NAME, true),
            col("pubowner", OID, true),
            col("puballtables", BOOL, true),
            col("pubinsert", BOOL, true),
            col("pubupdate", BOOL, true),
            col("pubdelete", BOOL, true),
            col("pubtruncate", BOOL, true),
            col("pubviaroot", BOOL, true),
        ],
    },
    SystemRelation {
        oid: PG_SUBSCRIPTION_REL_RELATION,
        name: "pg_subscription_rel",
        columns: &[
            col("srsubid", OID, true),
            col("srrelid", OID, true),
            col("srsubstate", CHAR, true),
            col("srsublsn", PG_LSN, false),
        ],
    },
    SystemRelation {
        oid: PG_PUBLICATION_REL_RELATION,
        name: "pg_publication_rel",
        columns: &[
            col("oid", OID, true),
            col("prpubid", OID, true),
            col("prrelid", OID, true),
            col("prqual", TEXT, false),
            col("prattrs", TEXT, false),
        ],
    },
    SystemRelation {
        oid: PG_PUBLICATION_NAMESPACE_RELATION,
        name: "pg_publication_namespace",
        columns: &[
            col("oid", OID, true),
            col("pnpubid", OID, true),
            col("pnnspid", OID, true),
        ],
    },
];

/// A system catalog whose rows are stored generically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxCatalog {
    /// Relation OID.
    pub oid: Oid,
    /// Relation name.
    pub name: &'static str,
    /// Column positions that form the row key, in order.
    pub key_columns: &'static [usize],
}

/// The auxiliary catalogs and their natural keys.
pub const AUX_CATALOGS: &[AuxCatalog] = &[
    AuxCatalog {
        oid: PG_ATTRDEF_RELATION,
        name: "pg_attrdef",
        key_columns: &[1, 2],
    },
    AuxCatalog {
        oid: PG_TABLESPACE_RELATION,
        name: "pg_tablespace",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_SHDEPEND_RELATION,
        name: "pg_shdepend",
        key_columns: &[0, 1, 2, 3, 4, 5],
    },
    AuxCatalog {
        oid: PG_SHDESCRIPTION_RELATION,
        name: "pg_shdescription",
        key_columns: &[0, 1],
    },
    AuxCatalog {
        oid: PG_LANGUAGE_RELATION,
        name: "pg_language",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_DESCRIPTION_RELATION,
        name: "pg_description",
        key_columns: &[0, 1, 2],
    },
    AuxCatalog {
        oid: PG_STATISTIC_RELATION,
        name: "pg_statistic",
        key_columns: &[0, 1, 2],
    },
    AuxCatalog {
        oid: PG_INHERITS_RELATION,
        name: "pg_inherits",
        key_columns: &[0, 1],
    },
    AuxCatalog {
        oid: PG_PARTITIONED_TABLE_RELATION,
        name: "pg_partitioned_table",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_COLLATION_RELATION,
        name: "pg_collation",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_EXTENSION_RELATION,
        name: "pg_extension",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_ENUM_RELATION,
        name: "pg_enum",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_TRIGGER_RELATION,
        name: "pg_trigger",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_REWRITE_RELATION,
        name: "pg_rewrite",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_POLICY_RELATION,
        name: "pg_policy",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_PUBLICATION_RELATION,
        name: "pg_publication",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_SUBSCRIPTION_RELATION,
        name: "pg_subscription",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_SUBSCRIPTION_REL_RELATION,
        name: "pg_subscription_rel",
        key_columns: &[0, 1],
    },
    AuxCatalog {
        oid: PG_PUBLICATION_REL_RELATION,
        name: "pg_publication_rel",
        key_columns: &[0],
    },
    AuxCatalog {
        oid: PG_PUBLICATION_NAMESPACE_RELATION,
        name: "pg_publication_namespace",
        key_columns: &[0],
    },
];

/// Returns the auxiliary catalog definition for `oid`.
pub fn aux_catalog(oid: Oid) -> Option<&'static AuxCatalog> {
    AUX_CATALOGS.iter().find(|entry| entry.oid == oid)
}

/// A system index over one or more key columns of a system relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemIndex {
    /// Index OID (`pg_class.oid` of the index in PostgreSQL numbering).
    pub oid: Oid,
    /// Index name (`pg_class.relname`).
    pub name: &'static str,
    /// Indexed relation OID (`pg_index.indrelid`).
    pub relation: Oid,
    /// Indexed column names, in key order.
    pub columns: &'static [&'static str],
    /// Whether the index enforces uniqueness.
    pub unique: bool,
}

/// The B-tree indexes over system relation key columns.
pub const SYSTEM_INDEXES: &[SystemIndex] = &[
    SystemIndex {
        oid: Oid::new(2662),
        name: "pg_class_oid_index",
        relation: PG_CLASS_RELATION,
        columns: &["oid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2663),
        name: "pg_class_relname_nsp_index",
        relation: PG_CLASS_RELATION,
        columns: &["relname", "relnamespace"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2679),
        name: "pg_attribute_relid_attnum_index",
        relation: PG_ATTRIBUTE_RELATION,
        columns: &["attrelid", "attnum"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2703),
        name: "pg_type_oid_index",
        relation: PG_TYPE_RELATION,
        columns: &["oid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2704),
        name: "pg_type_typname_nsp_index",
        relation: PG_TYPE_RELATION,
        columns: &["typname", "typnamespace"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2684),
        name: "pg_namespace_nspname_index",
        relation: PG_NAMESPACE_RELATION,
        columns: &["nspname"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2685),
        name: "pg_namespace_oid_index",
        relation: PG_NAMESPACE_RELATION,
        columns: &["oid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2690),
        name: "pg_proc_oid_index",
        relation: PG_PROC_RELATION,
        columns: &["oid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2671),
        name: "pg_database_datname_index",
        relation: PG_DATABASE_RELATION,
        columns: &["datname"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2677),
        name: "pg_authid_rolname_index",
        relation: PG_AUTHID_RELATION,
        columns: &["rolname"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2694),
        name: "pg_auth_members_role_member_index",
        relation: PG_AUTH_MEMBERS_RELATION,
        columns: &["roleid", "member"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2678),
        name: "pg_index_indexrelid_index",
        relation: PG_INDEX_RELATION,
        columns: &["indexrelid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2666),
        name: "pg_constraint_oid_index",
        relation: PG_CONSTRAINT_RELATION,
        columns: &["oid"],
        unique: true,
    },
    SystemIndex {
        oid: Oid::new(2673),
        name: "pg_depend_depender_index",
        relation: PG_DEPEND_RELATION,
        columns: &["classid", "objid", "objsubid"],
        unique: false,
    },
    SystemIndex {
        oid: Oid::new(2674),
        name: "pg_depend_reference_index",
        relation: PG_DEPEND_RELATION,
        columns: &["refclassid", "refobjid", "refobjsubid"],
        unique: false,
    },
];

/// Returns the system index named `name`.
pub fn system_index(name: &str) -> Option<&'static SystemIndex> {
    SYSTEM_INDEXES.iter().find(|entry| entry.name == name)
}

/// Returns the system index with OID `oid`.
pub fn system_index_by_oid(oid: Oid) -> Option<&'static SystemIndex> {
    SYSTEM_INDEXES.iter().find(|entry| entry.oid == oid)
}

/// One built-in access method, the in-memory form of a `pg_am` row.
///
/// OIDs and names match PostgreSQL's for the methods it defines. `columnar`
/// is Rusty PostgreSQL's own table access method and uses an OID below
/// [`crate::oid::FIRST_BOOTSTRAP_OBJECT_ID`] so it never collides with an
/// allocator-produced OID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessMethod {
    /// `pg_am.oid`.
    pub oid: Oid,
    /// `pg_am.amname`.
    pub name: &'static str,
    /// `pg_am.amhandler`, the handler function OID.
    pub handler: Oid,
    /// `pg_am.amtype`: `t` for a table access method, `i` for an index one.
    pub amtype: char,
}

/// The built-in access methods, in OID order.
pub const ACCESS_METHODS: &[AccessMethod] = &[
    AccessMethod {
        oid: crate::oid::HEAP_AM,
        name: "heap",
        handler: Oid::INVALID,
        amtype: 't',
    },
    AccessMethod {
        oid: crate::oid::BTREE_AM,
        name: "btree",
        handler: Oid::INVALID,
        amtype: 'i',
    },
    AccessMethod {
        oid: Oid::new(405),
        name: "hash",
        handler: Oid::INVALID,
        amtype: 'i',
    },
    AccessMethod {
        oid: crate::oid::GIN_AM,
        name: "gin",
        handler: Oid::INVALID,
        amtype: 'i',
    },
    AccessMethod {
        oid: crate::oid::BRIN_AM,
        name: "brin",
        handler: Oid::INVALID,
        amtype: 'i',
    },
    AccessMethod {
        oid: crate::oid::COLUMNAR_AM,
        name: "columnar",
        handler: Oid::INVALID,
        amtype: 't',
    },
];

/// Returns the access-method name for `oid`.
pub fn access_method_name(oid: Oid) -> Option<&'static str> {
    ACCESS_METHODS
        .iter()
        .find(|method| method.oid == oid)
        .map(|method| method.name)
}

/// Returns the access-method OID for `name`.
pub fn access_method_oid(name: &str) -> Option<Oid> {
    ACCESS_METHODS
        .iter()
        .find(|method| method.name == name)
        .map(|method| method.oid)
}

/// Returns the definition of `oid`, if it is a system relation.
pub fn system_relation(oid: Oid) -> Option<&'static SystemRelation> {
    SYSTEM_RELATIONS.iter().find(|entry| entry.oid == oid)
}

fn relation_name(oid: Oid) -> String {
    system_relation(oid).map_or_else(
        || format!("relation OID {}", oid.value()),
        |entry| format!("system relation {}", entry.name),
    )
}

/// The number of attributes of a system relation.
pub fn system_relation_width(oid: Oid) -> Option<usize> {
    system_relation(oid).map(|entry| entry.columns.len())
}

/// Returns the on-disk length in bytes of a value of `type_oid`
/// (`pg_attribute.attlen`), or `-1` for variable-length types.
pub fn type_length(type_oid: Oid) -> i16 {
    use rusty_types::oid::*;
    match type_oid.value() {
        OID_BOOL | OID_CHAR => 1,
        OID_INT2 => 2,
        OID_INT4 | OID_OID | OID_DATE | OID_FLOAT4 | OID_XID | OID_CID | OID_REGPROC
        | OID_REGPROCEDURE | OID_REGOPER | OID_REGOPERATOR | OID_REGCLASS
        | OID_REGTYPE | OID_REGCONFIG | OID_REGDICTIONARY | OID_REGNAMESPACE
        | OID_REGROLE => 4,
        OID_TID => 6,
        OID_INT8 | OID_FLOAT8 | OID_MONEY | OID_TIME | OID_TIMESTAMP | OID_TIMESTAMPTZ
        | OID_PG_LSN | OID_XID8 => 8,
        OID_TIMETZ => 12,
        OID_INTERVAL | OID_UUID => 16,
        OID_NAME => 64,
        _ => -1,
    }
}

/// Encodes an OID as the `int4` datum used in catalog rows and index keys.
pub fn oid_datum(oid: Oid) -> Datum {
    Datum::Int4(i32::from_ne_bytes(oid.value().to_ne_bytes()))
}

/// Encodes key values into the byte string used by catalog indexes.
///
/// Each value carries a type tag and a fixed or length-prefixed payload, so
/// two different key vectors never share an encoding.
///
/// # Errors
///
/// Returns [`CatalogError::InvalidOperation`] for a value type that cannot be
/// an index key.
pub fn encode_index_key(values: &[Datum]) -> Result<Vec<u8>, CatalogError> {
    let mut bytes = Vec::new();
    for value in values {
        match value {
            Datum::Null => bytes.push(0),
            Datum::Bool(value) => {
                bytes.push(1);
                bytes.push(u8::from(*value));
            }
            Datum::Int2(value) => {
                bytes.push(2);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Datum::Int4(value) => {
                bytes.push(3);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Datum::Int8(value) => {
                bytes.push(4);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => {
                bytes.push(5);
                bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
                bytes.extend_from_slice(value.as_bytes());
            }
            other => {
                return Err(CatalogError::InvalidOperation(format!(
                    "datum {other:?} cannot be an index key"
                )));
            }
        }
    }
    Ok(bytes)
}

/// Encodes the key of a system index from a system relation row.
///
/// The index's column names are resolved against the relation's schema, then
/// the selected values are encoded with [`encode_index_key`].
///
/// # Errors
///
/// Returns [`CatalogError::NotFound`] for an unknown relation and
/// [`CatalogError::InvalidOperation`] for an unknown column or an unencodable
/// key value.
pub fn encode_system_index_key(
    index: &SystemIndex,
    values: &[Datum],
) -> Result<Vec<u8>, CatalogError> {
    let relation = system_relation(index.relation).ok_or_else(|| {
        CatalogError::NotFound(format!("system relation OID {}", index.relation.value()))
    })?;
    let mut key = Vec::with_capacity(index.columns.len());
    for column in index.columns {
        let position = relation
            .columns
            .iter()
            .position(|candidate| candidate.name == *column)
            .ok_or_else(|| {
                CatalogError::InvalidOperation(format!(
                    "index {} names unknown column {column}",
                    index.name
                ))
            })?;
        key.push(values.get(position).cloned().unwrap_or(Datum::Null));
    }
    encode_index_key(&key)
}

/// A row of an auxiliary system catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct AuxRow {
    /// The catalog relation this row belongs to.
    pub catalog: Oid,
    /// Column values, in schema order.
    pub values: Vec<Datum>,
}

impl AuxRow {
    /// Creates an auxiliary row, checking the catalog and column count.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown auxiliary catalog
    /// and [`CatalogError::InvalidOperation`] for a wrong column count.
    pub fn new(catalog: Oid, values: Vec<Datum>) -> Result<Self, CatalogError> {
        let definition = aux_catalog(catalog).ok_or_else(|| {
            CatalogError::NotFound(format!("auxiliary catalog OID {}", catalog.value()))
        })?;
        let width = system_relation_width(catalog).unwrap_or(0);
        if values.len() != width {
            return Err(CatalogError::InvalidOperation(format!(
                "{} has {width} columns, got {}",
                definition.name,
                values.len()
            )));
        }
        Ok(Self { catalog, values })
    }

    /// Returns the catalog OID.
    pub fn catalog(&self) -> Oid {
        self.catalog
    }

    /// Returns the column values.
    pub fn values(&self) -> &[Datum] {
        &self.values
    }

    /// Encodes the natural key of this row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown auxiliary catalog and
    /// [`CatalogError::InvalidOperation`] for an unencodable key value.
    pub fn key(&self) -> Result<Vec<u8>, CatalogError> {
        let definition = aux_catalog(self.catalog).ok_or_else(|| {
            CatalogError::NotFound(format!("auxiliary catalog OID {}", self.catalog.value()))
        })?;
        let key: Vec<Datum> = definition
            .key_columns
            .iter()
            .map(|column| self.values.get(*column).cloned().unwrap_or(Datum::Null))
            .collect();
        encode_index_key(&key)
    }
}

// ---------------------------------------------------------------------------
// Datum helpers
// ---------------------------------------------------------------------------

fn u32_datum(value: u32) -> Datum {
    Datum::Int4(i32::from_ne_bytes(value.to_ne_bytes()))
}

fn text_datum(value: impl Into<String>) -> Datum {
    Datum::Text(value.into())
}

fn char_datum(code: char) -> Datum {
    Datum::Text(code.to_string())
}

fn oid_list(values: &[Oid]) -> Datum {
    Datum::Text(
        values
            .iter()
            .map(|oid| oid.value().to_string())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn i16_list(values: &[i16]) -> Datum {
    Datum::Text(
        values
            .iter()
            .map(i16::to_string)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn string_list(values: &[String]) -> Datum {
    Datum::Text(values.join("\u{1f}"))
}

fn acl_datum(acl: &Acl) -> Datum {
    if acl.is_empty() {
        Datum::Null
    } else {
        Datum::Text(acl.to_text())
    }
}

fn get(values: &[Datum], index: usize) -> &Datum {
    values.get(index).unwrap_or(&Datum::Null)
}

/// Decodes an OID from an `int4` or `int2` catalog datum.
pub fn datum_oid(value: &Datum) -> Option<Oid> {
    match value {
        Datum::Int2(raw) => Some(Oid::new(u32::from(u16::from_ne_bytes(i16::to_ne_bytes(
            *raw,
        ))))),
        Datum::Int4(raw) => Some(Oid::new(u32::from_ne_bytes(raw.to_ne_bytes()))),
        _ => None,
    }
}

fn as_oid(value: &Datum) -> Option<Oid> {
    match value {
        Datum::Int2(raw) => Some(Oid::new(u32::from(u16::from_ne_bytes(i16::to_ne_bytes(
            *raw,
        ))))),
        Datum::Int4(raw) => Some(Oid::new(u32::from_ne_bytes(raw.to_ne_bytes()))),
        Datum::Int8(raw) => u32::try_from(*raw).ok().map(Oid::new),
        _ => None,
    }
}

fn as_i16(value: &Datum) -> Option<i16> {
    match value {
        Datum::Int2(raw) => Some(*raw),
        Datum::Int4(raw) => i16::try_from(*raw).ok(),
        Datum::Int8(raw) => i16::try_from(*raw).ok(),
        _ => None,
    }
}

fn as_i32(value: &Datum) -> Option<i32> {
    match value {
        Datum::Int2(raw) => Some(i32::from(*raw)),
        Datum::Int4(raw) => Some(*raw),
        Datum::Int8(raw) => i32::try_from(*raw).ok(),
        _ => None,
    }
}

fn as_bool(value: &Datum) -> Option<bool> {
    match value {
        Datum::Bool(raw) => Some(*raw),
        _ => None,
    }
}

fn as_text(value: &Datum) -> Option<&str> {
    match value {
        Datum::Text(raw) | Datum::Json(raw) | Datum::Jsonb(raw) => Some(raw),
        _ => None,
    }
}

fn as_optional_text(value: &Datum) -> Option<Option<&str>> {
    match value {
        Datum::Null => Some(None),
        other => as_text(other).map(Some),
    }
}

fn field_error(relation: Oid, field: &str, value: &Datum) -> CatalogError {
    CatalogError::Corrupt(format!(
        "{}: column \"{field}\" has unexpected value {value:?}",
        relation_name(relation)
    ))
}

fn missing_error(relation: Oid, field: &str) -> CatalogError {
    CatalogError::Corrupt(format!(
        "{}: missing column \"{field}\"",
        relation_name(relation)
    ))
}

fn req_oid(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<Oid, CatalogError> {
    as_oid(get(values, index)).ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn req_i16(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<i16, CatalogError> {
    as_i16(get(values, index)).ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn req_i32(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<i32, CatalogError> {
    as_i32(get(values, index)).ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn req_bool(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<bool, CatalogError> {
    as_bool(get(values, index)).ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn req_text(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<String, CatalogError> {
    as_text(get(values, index))
        .map(str::to_owned)
        .ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn opt_text(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<Option<String>, CatalogError> {
    as_optional_text(get(values, index))
        .map(|value| value.map(str::to_owned))
        .ok_or_else(|| field_error(relation, field, get(values, index)))
}

fn opt_bool_or(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
    default: bool,
) -> Result<bool, CatalogError> {
    match values.get(index) {
        None | Some(Datum::Null) => Ok(default),
        Some(_) => req_bool(values, index, relation, field),
    }
}

fn opt_i16_or(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
    default: i16,
) -> Result<i16, CatalogError> {
    match values.get(index) {
        None | Some(Datum::Null) => Ok(default),
        Some(_) => req_i16(values, index, relation, field),
    }
}

fn opt_float4_or(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
    default: f32,
) -> Result<f32, CatalogError> {
    match values.get(index) {
        None | Some(Datum::Null) => Ok(default),
        Some(Datum::Float4(value)) => Ok(*value),
        Some(other) => Err(field_error(relation, field, other)),
    }
}

fn req_acl(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<Acl, CatalogError> {
    match opt_text(values, index, relation, field)? {
        Some(text) => Acl::parse(&text).map_err(|err| {
            CatalogError::Corrupt(format!(
                "{}: column \"{field}\": {err}",
                relation_name(relation)
            ))
        }),
        None => Ok(Acl::default()),
    }
}

fn req_char(
    values: &[Datum],
    index: usize,
    relation: Oid,
    field: &str,
) -> Result<char, CatalogError> {
    let text = req_text(values, index, relation, field)?;
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(character), None) => Ok(character),
        _ => Err(CatalogError::Corrupt(format!(
            "{}: column \"{field}\" is not a single character: {text:?}",
            relation_name(relation)
        ))),
    }
}

fn parse_oid_list(text: &str, relation: Oid, field: &str) -> Result<Vec<Oid>, CatalogError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split_whitespace()
        .map(|item| {
            item.parse::<u32>().map(Oid::new).map_err(|_| {
                CatalogError::Corrupt(format!(
                    "{}: column \"{field}\" has a bad OID list item {item:?}",
                    relation_name(relation)
                ))
            })
        })
        .collect()
}

fn parse_i16_list(text: &str, relation: Oid, field: &str) -> Result<Vec<i16>, CatalogError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split_whitespace()
        .map(|item| {
            item.parse::<i16>().map_err(|_| {
                CatalogError::Corrupt(format!(
                    "{}: column \"{field}\" has a bad attribute list item {item:?}",
                    relation_name(relation)
                ))
            })
        })
        .collect()
}

fn parse_string_list(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\u{1f}').map(str::to_owned).collect()
}

// ---------------------------------------------------------------------------
// Row encoding and decoding
// ---------------------------------------------------------------------------

/// A decoded catalog row, tagged by the system relation it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogRow {
    /// A `pg_namespace` row.
    Namespace(Namespace),
    /// A `pg_class` row.
    Relation(Relation),
    /// A `pg_attribute` row, with its table OID.
    Attribute {
        /// The relation the attribute belongs to (`attrelid`).
        relation: Oid,
        /// The attribute itself.
        attribute: Attribute,
    },
    /// A `pg_type` row.
    Type(TypeEntry),
    /// A `pg_proc` row.
    Function(FunctionEntry),
    /// A `pg_database` row.
    Database(DatabaseEntry),
    /// A `pg_authid` row.
    Role(RoleEntry),
    /// A `pg_auth_members` row.
    AuthMember(AuthMemberEntry),
    /// A `pg_index` row.
    Index(IndexEntry),
    /// A `pg_constraint` row.
    Constraint(ConstraintEntry),
    /// A `pg_depend` row.
    Dependency(Dependency),
    /// A `pg_am` row.
    AccessMethod {
        /// Access method OID.
        oid: Oid,
        /// Access method name.
        name: String,
        /// Handler function OID.
        handler: Oid,
        /// `t` for a table access method, `i` for an index one.
        amtype: char,
    },
    /// A row of an auxiliary catalog.
    Aux(AuxRow),
}

impl CatalogRow {
    /// Returns the system relation this row belongs to.
    pub fn relation_oid(&self) -> Oid {
        match self {
            Self::Namespace(_) => PG_NAMESPACE_RELATION,
            Self::Relation(_) => PG_CLASS_RELATION,
            Self::Attribute { .. } => PG_ATTRIBUTE_RELATION,
            Self::Type(_) => PG_TYPE_RELATION,
            Self::Function(_) => PG_PROC_RELATION,
            Self::Database(_) => PG_DATABASE_RELATION,
            Self::Role(_) => PG_AUTHID_RELATION,
            Self::AuthMember(_) => PG_AUTH_MEMBERS_RELATION,
            Self::Index(_) => PG_INDEX_RELATION,
            Self::Constraint(_) => PG_CONSTRAINT_RELATION,
            Self::Dependency(_) => PG_DEPEND_RELATION,
            Self::AccessMethod { .. } => PG_AM_RELATION,
            Self::Aux(row) => row.catalog,
        }
    }

    /// Encodes the row as the tuple values of its system relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an access method with no OID and
    /// [`CatalogError::Corrupt`] when a value cannot be represented.
    pub fn encode(&self) -> Result<Vec<Datum>, CatalogError> {
        let values = match self {
            Self::Namespace(namespace) => vec![
                oid_datum(namespace.oid),
                text_datum(&namespace.name),
                oid_datum(namespace.owner),
                acl_datum(&namespace.acl),
            ],
            Self::Relation(relation) => {
                let access_method =
                    access_method_oid(&relation.options.access_method).ok_or_else(|| {
                        CatalogError::NotFound(format!(
                            "access method \"{}\"",
                            relation.options.access_method
                        ))
                    })?;
                let natts = i16::try_from(relation.columns.len()).map_err(|_| {
                    CatalogError::Corrupt(format!(
                        "relation \"{}\" has too many columns",
                        relation.name
                    ))
                })?;
                vec![
                    oid_datum(relation.oid),
                    text_datum(&relation.name),
                    oid_datum(relation.namespace),
                    char_datum(relation.relkind.code()),
                    oid_datum(relation.owner),
                    oid_datum(access_method),
                    oid_datum(relation.oid),
                    char_datum(relation.persistence.code()),
                    Datum::Int2(natts),
                    acl_datum(&relation.acl),
                    Datum::Bool(false),
                    Datum::Bool(relation.is_partition()),
                    relation
                        .partition_bound
                        .as_ref()
                        .map_or(Datum::Null, |bound| text_datum(bound.render_display())),
                    Datum::Bool(relation.row_security),
                    Datum::Bool(relation.force_row_security),
                    Datum::Int4(relation.relpages),
                    Datum::Float4(relation.reltuples),
                    Datum::Int4(relation.relallvisible),
                    Datum::Int4(relation.relallfrozen),
                ]
            }
            Self::Attribute {
                relation,
                attribute,
            } => vec![
                oid_datum(*relation),
                text_datum(&attribute.name),
                oid_datum(attribute.type_oid),
                Datum::Int2(attribute.attnum),
                Datum::Int4(attribute.typmod),
                Datum::Bool(attribute.not_null),
                Datum::Bool(attribute.dropped),
                acl_datum(&attribute.acl),
                Datum::Int2(type_length(attribute.type_oid)),
                Datum::Bool(attribute.default_expr.is_some()),
                Datum::Text(String::new()),
                Datum::Text(String::new()),
            ],
            Self::Type(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                oid_datum(entry.namespace),
                Datum::Int2(entry.typlen),
                Datum::Bool(entry.typbyval),
                char_datum(entry.category.code()),
                oid_datum(entry.array_oid),
                oid_datum(entry.element_oid),
            ],
            Self::Function(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                oid_datum(entry.namespace),
                oid_datum(entry.owner),
                oid_datum(entry.return_type),
                oid_list(&entry.arg_types),
                text_datum(&entry.source),
                char_datum(entry.kind.code()),
                char_datum(entry.volatility.code()),
                Datum::Bool(entry.strict),
                acl_datum(&entry.acl),
                Datum::Bool(false),
                Datum::Bool(false),
                Datum::Bool(false),
                Datum::Float4(100.0),
                Datum::Float4(0.0),
                Datum::Null,
                Datum::Text("u".to_owned()),
            ],
            Self::Database(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                oid_datum(entry.owner),
                u32_datum(entry.encoding),
                Datum::Bool(entry.allow_connections),
                Datum::Bool(entry.is_template),
                acl_datum(&entry.acl),
            ],
            Self::Role(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                Datum::Bool(entry.superuser),
                Datum::Bool(entry.inherit),
                Datum::Bool(entry.create_role),
                Datum::Bool(entry.create_db),
                Datum::Bool(entry.login),
                Datum::Bool(entry.replication),
                Datum::Bool(entry.bypass_rls),
                Datum::Int4(entry.connection_limit),
                entry
                    .password
                    .as_ref()
                    .map_or(Datum::Null, |password| text_datum(password.clone())),
            ],
            Self::AuthMember(entry) => vec![
                oid_datum(entry.oid),
                oid_datum(entry.role),
                oid_datum(entry.member),
                oid_datum(entry.grantor),
                Datum::Bool(entry.admin_option),
                Datum::Bool(entry.inherit_option),
                Datum::Bool(entry.set_option),
            ],
            Self::Index(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                oid_datum(entry.namespace),
                oid_datum(entry.relation),
                oid_datum(entry.access_method),
                Datum::Bool(entry.unique),
                Datum::Bool(entry.primary),
                i16_list(&entry.columns),
                string_list(&entry.expressions),
                entry
                    .predicate
                    .as_ref()
                    .map_or(Datum::Null, |predicate| text_datum(predicate.clone())),
                Datum::Bool(entry.clustered),
                Datum::Bool(entry.valid),
            ],
            Self::Constraint(entry) => vec![
                oid_datum(entry.oid),
                text_datum(&entry.name),
                oid_datum(entry.namespace),
                oid_datum(entry.relation),
                char_datum(entry.kind.code()),
                i16_list(&entry.columns),
                entry
                    .expression
                    .as_ref()
                    .map_or(Datum::Null, |expression| text_datum(expression.clone())),
                oid_datum(entry.index_oid),
                oid_datum(entry.referenced_relation),
                if entry.referenced_columns.is_empty() {
                    Datum::Null
                } else {
                    i16_list(&entry.referenced_columns)
                },
                char_datum(entry.on_delete.code()),
                char_datum(entry.on_update.code()),
            ],
            Self::Dependency(dependency) => vec![
                oid_datum(dependency.dependent.class),
                oid_datum(dependency.dependent.object),
                u32_datum(dependency.dependent.sub_id),
                oid_datum(dependency.referenced.class),
                oid_datum(dependency.referenced.object),
                u32_datum(dependency.referenced.sub_id),
                char_datum(dependency.kind.code()),
            ],
            Self::AccessMethod {
                oid,
                name,
                handler,
                amtype,
            } => vec![
                oid_datum(*oid),
                text_datum(name.clone()),
                oid_datum(*handler),
                char_datum(*amtype),
            ],
            Self::Aux(row) => row.values.clone(),
        };
        Ok(values)
    }

    /// Decodes a tuple of `relation` into a catalog row.
    ///
    /// `access_methods` maps `pg_am` OIDs to names and is used for
    /// `pg_class.relam`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Corrupt`] when the tuple is too short, has a
    /// wrong value type, or carries an unknown enum or access-method code.
    pub fn decode(
        relation: Oid,
        values: &[Datum],
        access_methods: &BTreeMap<Oid, String>,
    ) -> Result<Self, CatalogError> {
        let padded;
        let values = match system_relation_width(relation) {
            Some(width) if values.len() < width => {
                // pg_class rows written before relpages/reltuples were added
                // have 15 columns; pad them so the trailing fields default.
                if relation == PG_CLASS_RELATION && values.len() >= 15 {
                    let mut row = values.to_vec();
                    row.resize(width, Datum::Null);
                    padded = row;
                    padded.as_slice()
                } else if relation == PG_EXTENSION_RELATION && values.len() >= 6 {
                    // pg_extension rows written before extconfig/extcondition
                    // were added have 6 columns; pad them with NULL.
                    let mut row = values.to_vec();
                    row.resize(width, Datum::Null);
                    padded = row;
                    padded.as_slice()
                } else if relation == PG_PROC_RELATION && values.len() >= 11 {
                    // pg_proc rows written before the PostgreSQL-compatible
                    // routine columns were added have 11 columns (or 14 when
                    // the old prolang/proargnames/proargmodes aliases were
                    // stored after them).
                    let mut row = if values.len() <= 14 {
                        values[..11].to_vec()
                    } else {
                        values.to_vec()
                    };
                    row.resize(width, Datum::Null);
                    padded = row;
                    padded.as_slice()
                } else if relation == PG_ATTRIBUTE_RELATION && values.len() >= 8 {
                    // pg_attribute rows written before attlen/atthasdef/
                    // attidentity/attgenerated were added have 8 columns, or
                    // 9 when the old atthasdef alias was stored last.
                    let row = if values.len() == 9 && matches!(values[8], Datum::Bool(_)) {
                        let mut row = values[..8].to_vec();
                        row.push(Datum::Null);
                        row.push(values[8].clone());
                        row.resize(width, Datum::Null);
                        row
                    } else {
                        let mut row = values.to_vec();
                        row.resize(width, Datum::Null);
                        row
                    };
                    padded = row;
                    padded.as_slice()
                } else {
                    return Err(CatalogError::Corrupt(format!(
                        "{}: row has {} columns, expected {width}",
                        relation_name(relation),
                        values.len()
                    )));
                }
            }
            Some(width) if values.len() > width => &values[..width],
            _ => values,
        };
        if aux_catalog(relation).is_some() {
            return Ok(Self::Aux(AuxRow {
                catalog: relation,
                values: values.to_vec(),
            }));
        }
        match relation {
            PG_NAMESPACE_RELATION => Ok(Self::Namespace(
                Namespace::new(
                    req_oid(values, 0, relation, "oid")?,
                    req_text(values, 1, relation, "nspname")?,
                    req_oid(values, 2, relation, "nspowner")?,
                )?
                .with_acl(req_acl(values, 3, relation, "nspacl")?),
            )),
            PG_CLASS_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "relname")?;
                let namespace = req_oid(values, 2, relation, "relnamespace")?;
                let kind_code = req_char(values, 3, relation, "relkind")?;
                let kind = RelKind::from_code(kind_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown relkind {kind_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let owner = req_oid(values, 4, relation, "relowner")?;
                let am_oid = req_oid(values, 5, relation, "relam")?;
                let access_method = access_methods.get(&am_oid).cloned().ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown access method OID {}",
                        relation_name(relation),
                        am_oid.value()
                    ))
                })?;
                let persistence_code = req_char(values, 7, relation, "relpersistence")?;
                let persistence = Persistence::from_code(persistence_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown relpersistence {persistence_code:?}",
                        relation_name(relation)
                    ))
                })?;
                // relnatts is derived from pg_attribute rows and is validated
                // for shape only.
                let _ = req_i16(values, 8, relation, "relnatts")?;
                let mut entry = Relation::new(oid, name, namespace, kind, owner)?;
                entry.options = RelationOptions {
                    access_method,
                    fillfactor: None,
                    tablespace: Oid::INVALID,
                };
                entry.persistence = persistence;
                entry.acl = req_acl(values, 9, relation, "relacl")?;
                // relhassubclass, relispartition and relpartbound are
                // validated for shape only; inheritance links are rebuilt from
                // pg_inherits and the relation metadata file.
                let _ = req_bool(values, 10, relation, "relhassubclass")?;
                let _ = req_bool(values, 11, relation, "relispartition")?;
                let _ = values.get(12);
                entry.row_security = req_bool(values, 13, relation, "relrowsecurity")?;
                entry.force_row_security = req_bool(values, 14, relation, "relforcerowsecurity")?;
                entry.relpages = match values.get(15) {
                    None | Some(Datum::Null) => 0,
                    Some(_) => req_i32(values, 15, relation, "relpages")?,
                };
                entry.reltuples = match values.get(16) {
                    None | Some(Datum::Null) => -1.0,
                    Some(Datum::Float4(value)) => *value,
                    Some(_) => return Err(field_error(relation, "reltuples", get(values, 16))),
                };
                entry.relallvisible = match values.get(17) {
                    None | Some(Datum::Null) => 0,
                    Some(_) => req_i32(values, 17, relation, "relallvisible")?,
                };
                entry.relallfrozen = match values.get(18) {
                    None | Some(Datum::Null) => 0,
                    Some(_) => req_i32(values, 18, relation, "relallfrozen")?,
                };
                Ok(Self::Relation(entry))
            }
            PG_ATTRIBUTE_RELATION => {
                let relation = req_oid(values, 0, relation, "attrelid")?;
                let name = req_text(values, 1, relation, "attname")?;
                let type_oid = req_oid(values, 2, relation, "atttypid")?;
                let attnum = req_i16(values, 3, relation, "attnum")?;
                let typmod = req_i32(values, 4, relation, "atttypmod")?;
                let not_null = req_bool(values, 5, relation, "attnotnull")?;
                let dropped = req_bool(values, 6, relation, "attisdropped")?;
                let acl = req_acl(values, 7, relation, "attacl")?;
                let _attlen = opt_i16_or(values, 8, relation, "attlen", type_length(type_oid))?;
                let _atthasdef = opt_bool_or(values, 9, relation, "atthasdef", false)?;
                let _attidentity = opt_text(values, 10, relation, "attidentity")?;
                let _attgenerated = opt_text(values, 11, relation, "attgenerated")?;
                let mut attribute = Attribute::new(name, type_oid, attnum)?;
                attribute.typmod = typmod;
                attribute.not_null = not_null;
                attribute.dropped = dropped;
                attribute.acl = acl;
                Ok(Self::Attribute {
                    relation,
                    attribute,
                })
            }
            PG_TYPE_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "typname")?;
                let namespace = req_oid(values, 2, relation, "typnamespace")?;
                let typlen = req_i16(values, 3, relation, "typlen")?;
                let typbyval = req_bool(values, 4, relation, "typbyval")?;
                let category_code = req_char(values, 5, relation, "typcategory")?;
                let category = TypeCategory::from_code(category_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown typcategory {category_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let array_oid = req_oid(values, 6, relation, "typarray")?;
                let element_oid = req_oid(values, 7, relation, "typelem")?;
                let mut entry = TypeEntry::new(oid, name, namespace, typlen, typbyval, category)?;
                entry.array_oid = array_oid;
                entry.element_oid = element_oid;
                Ok(Self::Type(entry))
            }
            PG_PROC_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "proname")?;
                let namespace = req_oid(values, 2, relation, "pronamespace")?;
                let owner = req_oid(values, 3, relation, "proowner")?;
                let return_type = req_oid(values, 4, relation, "prorettype")?;
                let arg_types = parse_oid_list(
                    &req_text(values, 5, relation, "proargtypes")?,
                    relation,
                    "proargtypes",
                )?;
                let source = req_text(values, 6, relation, "prosrc")?;
                let kind_code = req_char(values, 7, relation, "prokind")?;
                let kind = FunctionKind::from_code(kind_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown prokind {kind_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let volatility_code = req_char(values, 8, relation, "provolatile")?;
                let volatility = Volatility::from_code(volatility_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown provolatile {volatility_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let strict = req_bool(values, 9, relation, "proisstrict")?;
                let acl = req_acl(values, 10, relation, "proacl")?;
                let _prosecdef = opt_bool_or(values, 11, relation, "prosecdef", false)?;
                let _proleakproof = opt_bool_or(values, 12, relation, "proleakproof", false)?;
                let _proretset = opt_bool_or(values, 13, relation, "proretset", false)?;
                let _procost = opt_float4_or(values, 14, relation, "procost", 100.0)?;
                let _prorows = opt_float4_or(values, 15, relation, "prorows", 0.0)?;
                let _proconfig = values.get(16);
                let _proparallel = opt_text(values, 17, relation, "proparallel")?;
                let mut entry = FunctionEntry::new(
                    oid,
                    name,
                    namespace,
                    owner,
                    arg_types,
                    return_type,
                    source,
                )?;
                entry.kind = kind;
                entry.volatility = volatility;
                entry.strict = strict;
                entry.acl = acl;
                Ok(Self::Function(entry))
            }
            PG_AUTHID_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "rolname")?;
                let mut entry = RoleEntry::new(oid, name)?;
                entry.superuser = req_bool(values, 2, relation, "rolsuper")?;
                entry.inherit = req_bool(values, 3, relation, "rolinherit")?;
                entry.create_role = req_bool(values, 4, relation, "rolcreaterole")?;
                entry.create_db = req_bool(values, 5, relation, "rolcreatedb")?;
                entry.login = req_bool(values, 6, relation, "rolcanlogin")?;
                entry.replication = req_bool(values, 7, relation, "rolreplication")?;
                entry.bypass_rls = req_bool(values, 8, relation, "rolbypassrls")?;
                entry.connection_limit = req_i32(values, 9, relation, "rolconnlimit")?;
                entry.password = opt_text(values, 10, relation, "rolpassword")?;
                Ok(Self::Role(entry))
            }
            PG_AUTH_MEMBERS_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let role = req_oid(values, 1, relation, "roleid")?;
                let member = req_oid(values, 2, relation, "member")?;
                let grantor = req_oid(values, 3, relation, "grantor")?;
                let admin_option = req_bool(values, 4, relation, "admin_option")?;
                let inherit_option = req_bool(values, 5, relation, "inherit_option")?;
                let set_option = req_bool(values, 6, relation, "set_option")?;
                Ok(Self::AuthMember(AuthMemberEntry {
                    oid,
                    role,
                    member,
                    grantor,
                    admin_option,
                    inherit_option,
                    set_option,
                }))
            }
            PG_DATABASE_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "datname")?;
                let owner = req_oid(values, 2, relation, "datdba")?;
                let mut entry = DatabaseEntry::new(oid, name, owner)?;
                entry.encoding =
                    u32::from_ne_bytes(req_i32(values, 3, relation, "encoding")?.to_ne_bytes());
                entry.allow_connections = req_bool(values, 4, relation, "datallowconn")?;
                entry.is_template = req_bool(values, 5, relation, "datistemplate")?;
                entry.acl = req_acl(values, 6, relation, "datacl")?;
                Ok(Self::Database(entry))
            }
            PG_AM_RELATION => Ok(Self::AccessMethod {
                oid: req_oid(values, 0, relation, "oid")?,
                name: req_text(values, 1, relation, "amname")?,
                handler: req_oid(values, 2, relation, "amhandler")?,
                amtype: req_char(values, 3, relation, "amtype")?,
            }),
            PG_CONSTRAINT_RELATION => {
                let oid = req_oid(values, 0, relation, "oid")?;
                let name = req_text(values, 1, relation, "conname")?;
                let namespace = req_oid(values, 2, relation, "connamespace")?;
                let relation_oid = req_oid(values, 3, relation, "conrelid")?;
                let kind_code = req_char(values, 4, relation, "contype")?;
                let kind = ConstraintKind::from_code(kind_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown contype {kind_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let columns = match opt_text(values, 5, relation, "conkey")? {
                    Some(text) => parse_i16_list(&text, relation, "conkey")?,
                    None => Vec::new(),
                };
                let expression = opt_text(values, 6, relation, "consrc")?;
                let index_oid = req_oid(values, 7, relation, "conindid")?;
                let referenced_relation = req_oid(values, 8, relation, "confrelid")?;
                let referenced_columns = match opt_text(values, 9, relation, "confkey")? {
                    Some(text) => parse_i16_list(&text, relation, "confkey")?,
                    None => Vec::new(),
                };
                let on_delete_code = req_char(values, 10, relation, "confdeltype")?;
                let on_delete = ForeignKeyAction::from_code(on_delete_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown confdeltype {on_delete_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let on_update_code = req_char(values, 11, relation, "confupdtype")?;
                let on_update = ForeignKeyAction::from_code(on_update_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown confupdtype {on_update_code:?}",
                        relation_name(relation)
                    ))
                })?;
                let mut entry = ConstraintEntry::new(oid, name, namespace, relation_oid, kind)?;
                entry.columns = columns;
                entry.referenced_columns = referenced_columns;
                entry.expression = expression;
                entry.index_oid = index_oid;
                entry.referenced_relation = referenced_relation;
                entry.on_delete = on_delete;
                entry.on_update = on_update;
                Ok(Self::Constraint(entry))
            }
            PG_DEPEND_RELATION => {
                let dependent = ObjectAddress::with_sub_id(
                    req_oid(values, 0, relation, "classid")?,
                    req_oid(values, 1, relation, "objid")?,
                    u32::from_ne_bytes(req_i32(values, 2, relation, "objsubid")?.to_ne_bytes()),
                );
                let referenced = ObjectAddress::with_sub_id(
                    req_oid(values, 3, relation, "refclassid")?,
                    req_oid(values, 4, relation, "refobjid")?,
                    u32::from_ne_bytes(req_i32(values, 5, relation, "refobjsubid")?.to_ne_bytes()),
                );
                let kind_code = req_char(values, 6, relation, "deptype")?;
                let kind = DependencyKind::from_code(kind_code).ok_or_else(|| {
                    CatalogError::Corrupt(format!(
                        "{}: unknown deptype {kind_code:?}",
                        relation_name(relation)
                    ))
                })?;
                Ok(Self::Dependency(Dependency::new(
                    dependent, referenced, kind,
                )))
            }
            PG_INDEX_RELATION => {
                let oid = req_oid(values, 0, relation, "indexrelid")?;
                let name = req_text(values, 1, relation, "indexname")?;
                let namespace = req_oid(values, 2, relation, "indexnamespace")?;
                let table = req_oid(values, 3, relation, "indrelid")?;
                let access_method = req_oid(values, 4, relation, "indam")?;
                let mut entry = IndexEntry::new(oid, name, namespace, table, access_method)?;
                entry.unique = req_bool(values, 5, relation, "indisunique")?;
                entry.primary = req_bool(values, 6, relation, "indisprimary")?;
                entry.columns = match opt_text(values, 7, relation, "indkey")? {
                    Some(text) => parse_i16_list(&text, relation, "indkey")?,
                    None => Vec::new(),
                };
                entry.expressions = parse_string_list(&req_text(values, 8, relation, "indexprs")?);
                entry.predicate = opt_text(values, 9, relation, "indpred")?;
                entry.clustered = req_bool(values, 10, relation, "indisclustered")?;
                entry.valid = req_bool(values, 11, relation, "indisvalid")?;
                Ok(Self::Index(entry))
            }
            other => Err(missing_error(other, "row")),
        }
    }

    /// Returns `true` when this row describes or refers to relation `oid`.
    ///
    /// Used when dropping a relation to remove its `pg_class`,
    /// `pg_attribute`, `pg_index`, `pg_constraint` and `pg_depend` rows.
    pub fn references_relation(&self, oid: Oid) -> bool {
        match self {
            Self::Relation(relation) => relation.oid == oid,
            Self::Attribute { relation, .. } => *relation == oid,
            Self::Index(index) => index.relation == oid,
            Self::Constraint(constraint) => constraint.relation == oid,
            Self::AuthMember(entry) => entry.role == oid || entry.member == oid,
            Self::Dependency(dependency) => {
                (dependency.dependent.class == PG_CLASS_RELATION
                    && dependency.dependent.object == oid)
                    || (dependency.referenced.class == PG_CLASS_RELATION
                        && dependency.referenced.object == oid)
            }
            Self::Namespace(_)
            | Self::Type(_)
            | Self::Function(_)
            | Self::Database(_)
            | Self::Role(_)
            | Self::AccessMethod { .. }
            | Self::Aux(_) => false,
        }
    }

    /// Returns the catalog addresses this row identifies.
    ///
    /// Dependency rows contribute nothing here; index lookups handle their
    /// two ends explicitly.
    pub fn object_addresses(&self) -> Vec<ObjectAddress> {
        match self {
            Self::Namespace(entry) => vec![ObjectAddress::new(PG_NAMESPACE_RELATION, entry.oid)],
            Self::Relation(entry) => vec![ObjectAddress::new(PG_CLASS_RELATION, entry.oid)],
            Self::Attribute {
                relation,
                attribute,
            } => vec![ObjectAddress::with_sub_id(
                PG_ATTRIBUTE_RELATION,
                *relation,
                u32::try_from(attribute.attnum).unwrap_or(0),
            )],
            Self::Type(entry) => vec![ObjectAddress::new(PG_TYPE_RELATION, entry.oid)],
            Self::Function(entry) => vec![ObjectAddress::new(PG_PROC_RELATION, entry.oid)],
            Self::Database(entry) => vec![ObjectAddress::new(PG_DATABASE_RELATION, entry.oid)],
            Self::Role(entry) => vec![ObjectAddress::new(PG_AUTHID_RELATION, entry.oid)],
            Self::AuthMember(entry) => {
                vec![ObjectAddress::new(PG_AUTH_MEMBERS_RELATION, entry.oid)]
            }
            Self::Index(entry) => vec![ObjectAddress::new(PG_INDEX_RELATION, entry.oid)],
            Self::Constraint(entry) => vec![ObjectAddress::new(PG_CONSTRAINT_RELATION, entry.oid)],
            Self::AccessMethod { oid, .. } => vec![ObjectAddress::new(PG_AM_RELATION, *oid)],
            Self::Dependency(_) | Self::Aux(_) => Vec::new(),
        }
    }

    /// Returns `true` when this row is the attribute `attnum` of `relation`.
    pub fn is_attribute_of(&self, relation: Oid, attnum: i16) -> bool {
        matches!(
            self,
            Self::Attribute { relation: table, attribute }
                if *table == relation && attribute.attnum == attnum
        )
    }

    /// Returns the natural key of this row as encoded bytes.
    ///
    /// The key is what catalog WAL records carry and what redo uses to decide
    /// whether a row was already applied.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidOperation`] when a key value cannot be
    /// encoded and [`CatalogError::NotFound`] for an auxiliary row of an
    /// unknown catalog.
    pub fn natural_key(&self) -> Result<Vec<u8>, CatalogError> {
        let values: Vec<Datum> = match self {
            Self::Namespace(entry) => vec![oid_datum(entry.oid)],
            Self::Relation(entry) => vec![oid_datum(entry.oid)],
            Self::Attribute {
                relation,
                attribute,
            } => vec![oid_datum(*relation), Datum::Int2(attribute.attnum)],
            Self::Type(entry) => vec![oid_datum(entry.oid)],
            Self::Function(entry) => vec![oid_datum(entry.oid)],
            Self::Database(entry) => vec![oid_datum(entry.oid)],
            Self::Role(entry) => vec![oid_datum(entry.oid)],
            Self::AuthMember(entry) => vec![oid_datum(entry.oid)],
            Self::Index(entry) => vec![oid_datum(entry.oid)],
            Self::Constraint(entry) => vec![oid_datum(entry.oid)],
            Self::Dependency(entry) => vec![
                oid_datum(entry.dependent.class),
                oid_datum(entry.dependent.object),
                u32_datum(entry.dependent.sub_id),
                oid_datum(entry.referenced.class),
                oid_datum(entry.referenced.object),
                u32_datum(entry.referenced.sub_id),
            ],
            Self::AccessMethod { oid, .. } => vec![oid_datum(*oid)],
            Self::Aux(row) => return row.key(),
        };
        encode_index_key(&values)
    }
}
