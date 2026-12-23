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
    ACCESS_METHODS, BOOTSTRAP_SUPERUSER, Catalog, CatalogStore, INFORMATION_SCHEMA_NAMESPACE,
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
