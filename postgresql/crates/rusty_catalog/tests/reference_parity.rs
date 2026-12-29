//! Golden tests for bootstrap catalog contents against PostgreSQL 18.
//!
//! The expected values were captured from a stock PostgreSQL 18 server with
//! `psql -Atc`, for example:
//!
//! ```text
//! SELECT oid, nspname FROM pg_namespace
//!  WHERE nspname IN ('pg_catalog','pg_toast','public','information_schema')
//!  ORDER BY oid;
//! ```
//!
//! Only stable columns are compared; volatile values (timestamps, backend
//! PIDs, passwords) are never selected. The live differential test at the end
//! re-runs a subset of the queries against the reference server when
//! `RUSTY_REFERENCE_CONTAINER` names its Docker container, and is skipped
//! otherwise.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    ACCESS_METHODS, BOOTSTRAP_SUPERUSER, Catalog, CatalogStore, INFORMATION_SCHEMA_NAMESPACE, Oid,
    PG_CATALOG_NAMESPACE, PG_DATABASE_OWNER_ROLE, PG_LANGUAGE_RELATION, PG_SHDESCRIPTION_RELATION,
    PG_TABLESPACE_RELATION, PG_TOAST_NAMESPACE, PUBLIC, PUBLIC_NAMESPACE, Privilege, datum_oid,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("rusty_catalog_{tag}_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn store(tag: &str) -> (TempRoot, CatalogStore) {
    let root = TempRoot::new(tag);
    let store = CatalogStore::create(root.path()).expect("create catalog store");
    (root, store)
}

/// Renders an auxiliary row as `|`-separated text, the shape `psql -At`
/// prints: SQL NULL is empty, and booleans are `t`/`f`.
fn row_text(values: &[rusty_types::Datum]) -> String {
    values
        .iter()
        .map(|value| match value {
            rusty_types::Datum::Null => String::new(),
            rusty_types::Datum::Bool(flag) => if *flag { "t" } else { "f" }.to_owned(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

// ---------------------------------------------------------------------------
// Namespaces
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_namespaces_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let actual: Vec<(u32, String)> = catalog
        .namespaces()
        .map(|namespace| (namespace.oid.value(), namespace.name.clone()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (PG_CATALOG_NAMESPACE.value(), "pg_catalog".to_owned()),
            (PG_TOAST_NAMESPACE.value(), "pg_toast".to_owned()),
            (PUBLIC_NAMESPACE.value(), "public".to_owned()),
            (
                INFORMATION_SCHEMA_NAMESPACE.value(),
                "information_schema".to_owned()
            ),
        ]
    );
}

#[test]
fn namespace_owners_and_acls_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let catalog_namespace = catalog.namespace("pg_catalog").unwrap();
    assert_eq!(catalog_namespace.owner, BOOTSTRAP_SUPERUSER);
    assert_eq!(catalog_namespace.acl.to_text(), "{10=UC/10,=U/10}");

    let public = catalog.namespace("public").unwrap();
    assert_eq!(public.owner, PG_DATABASE_OWNER_ROLE);
    assert_eq!(public.acl.to_text(), "{6171=UC/6171,=U/6171}");

    let information_schema = catalog.namespace("information_schema").unwrap();
    assert_eq!(information_schema.owner, BOOTSTRAP_SUPERUSER);
    assert_eq!(information_schema.acl.to_text(), "{10=UC/10,=U/10}");
}

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_roles_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let actual: Vec<(u32, String)> = catalog
        .roles()
        .map(|role| (role.oid.value(), role.name.clone()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (10, "postgres".to_owned()),
            (3373, "pg_monitor".to_owned()),
            (3374, "pg_read_all_settings".to_owned()),
            (3375, "pg_read_all_stats".to_owned()),
            (3377, "pg_stat_scan_tables".to_owned()),
            (4200, "pg_signal_backend".to_owned()),
            (4544, "pg_checkpoint".to_owned()),
            (4550, "pg_use_reserved_connections".to_owned()),
            (4569, "pg_read_server_files".to_owned()),
            (4570, "pg_write_server_files".to_owned()),
            (4571, "pg_execute_server_program".to_owned()),
            (6171, "pg_database_owner".to_owned()),
            (6181, "pg_read_all_data".to_owned()),
            (6182, "pg_write_all_data".to_owned()),
            (6304, "pg_create_subscription".to_owned()),
            (6337, "pg_maintain".to_owned()),
            (6392, "pg_signal_autovacuum_worker".to_owned()),
        ]
    );
}

#[test]
fn monitor_role_memberships_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let actual: Vec<(u32, u32, u32)> = catalog
        .auth_members()
        .map(|membership| {
            (
                membership.oid.value(),
                membership.role.value(),
                membership.member.value(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (10_308, 3374, 3373),
            (10_309, 3375, 3373),
            (10_310, 3377, 3373)
        ]
    );
    assert!(
        catalog
            .auth_members()
            .all(|membership| membership.grantor == BOOTSTRAP_SUPERUSER
                && !membership.admin_option)
    );
}

// ---------------------------------------------------------------------------
// Access methods and shared catalogs
// ---------------------------------------------------------------------------

#[test]
fn access_methods_match_postgresql() {
    let actual: Vec<(u32, &str, char)> = ACCESS_METHODS
        .iter()
        .map(|method| (method.oid.value(), method.name, method.amtype))
        .collect();
    assert_eq!(
        actual,
        vec![
            (2, "heap", 't'),
            (403, "btree", 'i'),
            (405, "hash", 'i'),
            (783, "gin", 'i'),
            (3580, "brin", 'i'),
            (8000, "columnar", 't'),
        ]
    );
}

#[test]
fn tablespaces_match_postgresql() {
    let (_root, store) = store("tablespace");
    let actual: Vec<String> = store
        .catalog()
        .aux_rows(PG_TABLESPACE_RELATION)
        .map(|row| row_text(row.values()))
        .collect();
    assert_eq!(actual, vec!["1663|pg_default|10||", "1664|pg_global|10||"]);
    store.close().expect("close store");
}

#[test]
fn languages_match_postgresql() {
    let (_root, store) = store("language");
    let actual: Vec<String> = store
        .catalog()
        .aux_rows(PG_LANGUAGE_RELATION)
        .map(|row| row_text(row.values()))
        .collect();
    assert_eq!(
        actual,
        vec![
            "12|internal|f|f|0|0|2246|",
            "13|c|f|f|0|0|2247|",
            "14|sql|f|t|0|0|2248|",
            "13647|plpgsql|t|t|13644|13645|13646|",
        ]
    );
    store.close().expect("close store");
}

#[test]
fn shared_database_descriptions_match_postgresql() {
    let (_root, store) = store("shdescription");
    let actual: Vec<String> = store
        .catalog()
        .aux_rows(PG_SHDESCRIPTION_RELATION)
        .map(|row| row_text(row.values()))
        .collect();
    assert_eq!(
        actual,
        vec![
            "1|1262|default template for new databases",
            "4|1262|unmodifiable empty database",
            "5|1262|default administrative connection database",
        ]
    );
    store.close().expect("close store");
}

#[test]
fn template_database_acls_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    for name in ["template0", "template1"] {
        let acl = &catalog.database(name).unwrap().acl;
        // `{=c/postgres,postgres=CTc/postgres}` in psql's display form.
        assert!(acl.has_privilege(PUBLIC, Privilege::Connect));
        assert!(!acl.has_privilege(PUBLIC, Privilege::Create));
        assert!(acl.has_privilege(BOOTSTRAP_SUPERUSER, Privilege::Create));
        assert!(acl.has_privilege(BOOTSTRAP_SUPERUSER, Privilege::Connect));
        assert!(acl.has_privilege(BOOTSTRAP_SUPERUSER, Privilege::Temporary));
    }
    assert!(catalog.database("postgres").unwrap().acl.is_empty());
}

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// `(oid, typname, typlen, typbyval, typcategory, typarray)` for every built-in
/// type `rusty_types` defines, captured from PostgreSQL 18's `pg_type`.
#[test]
fn core_types_match_postgresql() {
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let expected: &[(u32, &str, i16, bool, char, u32)] = &[
        (16, "bool", 1, true, 'B', 1000),
        (17, "bytea", -1, false, 'U', 1001),
        (18, "char", 1, true, 'Z', 1002),
        (19, "name", 64, false, 'S', 1003),
        (20, "int8", 8, true, 'N', 1016),
        (21, "int2", 2, true, 'N', 1005),
        (22, "int2vector", -1, false, 'A', 1006),
        (23, "int4", 4, true, 'N', 1007),
        (24, "regproc", 4, true, 'N', 1008),
        (25, "text", -1, false, 'S', 1009),
        (26, "oid", 4, true, 'N', 1028),
        (27, "tid", 6, false, 'U', 1010),
        (28, "xid", 4, true, 'U', 1011),
        (29, "cid", 4, true, 'U', 1012),
        (30, "oidvector", -1, false, 'A', 1013),
        (114, "json", -1, false, 'U', 199),
        (142, "xml", -1, false, 'U', 143),
        (600, "point", 16, false, 'G', 1017),
        (601, "lseg", 32, false, 'G', 1018),
        (602, "path", -1, false, 'G', 1019),
        (603, "box", 32, false, 'G', 1020),
        (604, "polygon", -1, false, 'G', 1027),
        (628, "line", 24, false, 'G', 629),
        (650, "cidr", -1, false, 'I', 651),
        (700, "float4", 4, true, 'N', 1021),
        (701, "float8", 8, true, 'N', 1022),
        (718, "circle", 24, false, 'G', 719),
        (774, "macaddr8", 8, false, 'U', 775),
        (790, "money", 8, true, 'N', 791),
        (829, "macaddr", 6, false, 'U', 1040),
        (869, "inet", -1, false, 'I', 1041),
        (1042, "bpchar", -1, false, 'S', 1014),
        (1043, "varchar", -1, false, 'S', 1015),
        (1082, "date", 4, true, 'D', 1182),
        (1083, "time", 8, true, 'D', 1183),
        (1114, "timestamp", 8, true, 'D', 1115),
        (1184, "timestamptz", 8, true, 'D', 1185),
        (1186, "interval", 16, false, 'T', 1187),
        (1560, "bit", -1, false, 'V', 1561),
        (1562, "varbit", -1, false, 'V', 1563),
        (1700, "numeric", -1, false, 'N', 1231),
        (2205, "regclass", 4, true, 'N', 2210),
        (2206, "regtype", 4, true, 'N', 2211),
        (2950, "uuid", 16, false, 'U', 2951),
        (3220, "pg_lsn", 8, true, 'U', 3221),
        (3614, "tsvector", -1, false, 'U', 3643),
        (3615, "tsquery", -1, false, 'U', 3645),
        (3802, "jsonb", -1, false, 'U', 3807),
        (3904, "int4range", -1, false, 'R', 3905),
        (3906, "numrange", -1, false, 'R', 3907),
        (3908, "tsrange", -1, false, 'R', 3909),
        (3910, "tstzrange", -1, false, 'R', 3911),
        (3912, "daterange", -1, false, 'R', 3913),
        (3926, "int8range", -1, false, 'R', 3927),
        (4072, "jsonpath", -1, false, 'U', 4073),
        (4089, "regnamespace", 4, true, 'N', 4090),
        (4096, "regrole", 4, true, 'N', 4097),
        (4451, "int4multirange", -1, false, 'R', 6150),
        (4532, "nummultirange", -1, false, 'R', 6151),
        (4533, "tsmultirange", -1, false, 'R', 6152),
        (4534, "tstzmultirange", -1, false, 'R', 6153),
        (4535, "datemultirange", -1, false, 'R', 6155),
        (4536, "int8multirange", -1, false, 'R', 6157),
        (5069, "xid8", 8, true, 'U', 271),
    ];
    for &(oid, name, typlen, typbyval, category, array_oid) in expected {
        let entry = catalog
            .type_by_oid(Oid::new(oid))
            .unwrap_or_else(|_| panic!("missing type {name} ({oid})"));
        assert_eq!(entry.name, name, "type {oid}");
        assert_eq!(entry.typlen, typlen, "type {name}");
        assert_eq!(entry.typbyval, typbyval, "type {name}");
        assert_eq!(entry.category.code(), category, "type {name}");
        assert_eq!(entry.array_oid.value(), array_oid, "type {name}");

        let array = catalog
            .type_by_oid(Oid::new(array_oid))
            .unwrap_or_else(|_| panic!("missing array type of {name}"));
        assert_eq!(array.name, format!("_{name}"));
        assert_eq!(array.element_oid, Oid::new(oid));
    }
}

// ---------------------------------------------------------------------------
// Live differential check
// ---------------------------------------------------------------------------

/// Runs `query` in the reference container, returning `psql -At` output lines.
fn reference_rows(container: &str, query: &str) -> Vec<String> {
    let output = Command::new("docker")
        .args([
            "exec", container, "psql", "-U", "postgres", "-d", "postgres", "-Atc", query,
        ])
        .output()
        .expect("run psql in the reference container");
    assert!(
        output.status.success(),
        "reference query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("reference output is UTF-8")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn live_reference_namespaces_and_tablespaces_match() {
    let Some(container) = std::env::var("RUSTY_REFERENCE_CONTAINER").ok() else {
        return;
    };

    let expected = reference_rows(
        &container,
        "SELECT oid || '|' || nspname FROM pg_namespace \
         WHERE nspname IN ('pg_catalog','pg_toast','public','information_schema') \
         ORDER BY oid",
    );
    let catalog = Catalog::bootstrap().expect("bootstrap catalog");
    let actual: Vec<String> = catalog
        .namespaces()
        .map(|namespace| format!("{}|{}", namespace.oid.value(), namespace.name))
        .collect();
    assert_eq!(actual, expected);

    let expected = reference_rows(
        &container,
        "SELECT oid || '|' || spcname || '|' || spcowner FROM pg_tablespace ORDER BY oid",
    );
    let (_root, store) = store("live_tablespace");
    let actual: Vec<String> = store
        .catalog()
        .aux_rows(PG_TABLESPACE_RELATION)
        .filter_map(|row| {
            Some(format!(
                "{}|{}|{}",
                datum_oid(&row.values()[0])?,
                row.values()[1],
                datum_oid(&row.values()[2])?
            ))
        })
        .collect();
    assert_eq!(actual, expected);
    store.close().expect("close store");
}
