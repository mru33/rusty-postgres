//! Tests for B-tree-backed system indexes, `ANALYZE`, `pg_attrdef` and
//! `pg_auth_members`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, CatalogError, CatalogStore, ObjectAddress, Oid,
    PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTH_MEMBERS_RELATION, PG_CATALOG_NAMESPACE,
    PG_CLASS_RELATION, PG_NAMESPACE_RELATION, PG_STATISTIC_RELATION, PUBLIC_NAMESPACE, Privilege,
    Privileges, RelKind, RoleEntry, SYSTEM_INDEXES, SYSTEM_RELATIONS, oid_datum,
};
use rusty_types::Datum;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rusty_catalog_idx_{tag}_{}_{}",
            std::process::id(),
            id
        ));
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

fn create_store(root: &TempRoot) -> CatalogStore {
    CatalogStore::create(root.path()).expect("create store")
}

fn open_store(root: &TempRoot) -> CatalogStore {
    CatalogStore::open(root.path()).expect("open store")
}

fn create_relation(store: &mut CatalogStore, name: &str) -> Oid {
    store
        .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .expect("create relation")
}

fn add_role(store: &mut CatalogStore, oid: Oid, name: &str) {
    store
        .add_role(RoleEntry::new(oid, name).expect("role"))
        .expect("add role");
}

fn select() -> Privileges {
    Privileges::from_bits(Privilege::Select.bit())
}

// ---------------------------------------------------------------------------
// Index-backed lookups and maintenance
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_index_files_exist() {
    let root = TempRoot::new("index_files");
    let store = create_store(&root);
    for index in SYSTEM_INDEXES {
        assert!(
            store.index_path(index.oid).exists(),
            "missing index file for {}",
            index.name
        );
    }
    store.close().expect("close");
}

#[test]
fn index_backed_pg_class_lookup() {
    let root = TempRoot::new("index_class");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "indexed_relation");
    let found = store
        .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
        .expect("lookup");
    assert_eq!(found, vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]);
    store.close().expect("close");
}

#[test]
fn index_backed_namespace_lookup() {
    let root = TempRoot::new("index_namespace");
    let mut store = create_store(&root);
    let found = store
        .lookup_by_index(
            "pg_namespace_nspname_index",
            &[Datum::Text("pg_catalog".into())],
        )
        .expect("lookup");
    assert_eq!(
        found,
        vec![ObjectAddress::new(
            PG_NAMESPACE_RELATION,
            PG_CATALOG_NAMESPACE
        )]
    );
    store.close().expect("close");
}

#[test]
fn index_backed_attribute_lookup() {
    let root = TempRoot::new("index_attribute");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "attribute_target");
    store
        .add_attribute(
            relation,
            Attribute::new("id", Oid::new(23), 1).expect("attribute"),
        )
        .expect("add attribute");
    let found = store
        .lookup_by_index(
            "pg_attribute_relid_attnum_index",
            &[oid_datum(relation), Datum::Int2(1)],
        )
        .expect("lookup");
    assert_eq!(
        found,
        vec![ObjectAddress::with_sub_id(
            PG_ATTRIBUTE_RELATION,
            relation,
            1
        )]
    );
    store.close().expect("close");
}

#[test]
fn index_backed_depend_lookup() {
    let root = TempRoot::new("index_depend");
    let mut store = create_store(&root);
    let found = store
        .lookup_by_index(
            "pg_depend_depender_index",
            &[
                oid_datum(PG_CLASS_RELATION),
                oid_datum(PG_CLASS_RELATION),
                Datum::Int4(0),
            ],
        )
        .expect("lookup");
    assert!(found.contains(&ObjectAddress::new(
        PG_NAMESPACE_RELATION,
        PG_CATALOG_NAMESPACE
    )));
    store.close().expect("close");
}

#[test]
fn index_backed_lookup_survives_reopen() {
    let root = TempRoot::new("index_reopen");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "reopen_target");
    store.close().expect("close");

    let mut store = open_store(&root);
    let found = store
        .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
        .expect("lookup");
    assert_eq!(found, vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]);
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

#[test]
fn index_is_maintained_on_drop() {
    let root = TempRoot::new("index_drop");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "drop_target");
    store.drop_relation(relation).expect("drop relation");
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup")
            .is_empty()
    );
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup")
            .is_empty()
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

#[test]
fn index_is_maintained_on_aborted_ddl() {
    let root = TempRoot::new("index_abort");
    let mut store = create_store(&root);
    let relation;
    {
        let mut transaction = store.transaction().expect("begin");
        relation = transaction
            .create_relation(
                PUBLIC_NAMESPACE,
                "aborted_relation",
                RelKind::Table,
                BOOTSTRAP_SUPERUSER,
            )
            .expect("stage relation");
        transaction.abort().expect("abort");
    }
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup")
            .is_empty()
    );
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup")
            .is_empty()
    );
    assert!(store.catalog().relation_by_oid(relation).is_err());
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

#[test]
fn index_is_maintained_after_an_acl_rewrite() {
    let root = TempRoot::new("index_acl");
    let mut store = create_store(&root);
    let alice = Oid::new(31_000);
    add_role(&mut store, alice, "index_alice");
    let relation = create_relation(&mut store, "acl_index_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, alice, object, select())
        .expect("grant");
    let found = store
        .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
        .expect("lookup");
    assert_eq!(found, vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]);
    store.close().expect("close");

    let mut store = open_store(&root);
    assert_eq!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(relation)])
            .expect("lookup"),
        vec![ObjectAddress::new(PG_CLASS_RELATION, relation)]
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

#[test]
fn index_lookup_rejects_an_unknown_index() {
    let root = TempRoot::new("index_unknown");
    let mut store = create_store(&root);
    let error = store
        .lookup_by_index("no_such_index", &[oid_datum(Oid::new(1))])
        .unwrap_err();
    assert!(matches!(error, CatalogError::NotFound(_)));
    store.close().expect("close");
}

#[test]
fn corrupt_index_is_detected() {
    let root = TempRoot::new("index_corrupt");
    let store = create_store(&root);
    let path = store.index_path(SYSTEM_INDEXES[0].oid);
    store.close().expect("close");

    fs::write(&path, vec![0xffu8; 8192]).expect("corrupt index");
    let error = CatalogStore::open(root.path()).expect_err("corrupt index must fail");
    assert!(
        matches!(error, CatalogError::Corrupt(_) | CatalogError::Storage(_)),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// ANALYZE / pg_statistic
// ---------------------------------------------------------------------------

fn sample() -> Vec<Vec<Datum>> {
    vec![
        vec![Datum::Int4(1), Datum::Text("a".into())],
        vec![Datum::Int4(2), Datum::Text("a".into())],
        vec![Datum::Int4(3), Datum::Null],
        vec![Datum::Int4(4), Datum::Text("b".into())],
    ]
}

#[test]
fn analyze_populates_pg_statistic() {
    let root = TempRoot::new("analyze");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "analyzed");
    let written = store
        .analyze_relation(relation, &sample())
        .expect("analyze");
    assert_eq!(written, 2);
    let rows: Vec<_> = store.catalog().aux_rows(PG_STATISTIC_RELATION).collect();
    assert_eq!(rows.len(), 2);

    let first = rows
        .iter()
        .find(|row| row.values[1] == Datum::Int2(1))
        .expect("column 1 statistics");
    match first.values[3] {
        Datum::Float4(fraction) => assert!(fraction.abs() < f32::EPSILON),
        ref other => panic!("expected float4 null fraction, got {other:?}"),
    }
    match first.values[5] {
        Datum::Float4(distinct) => assert!((distinct - 4.0).abs() < f32::EPSILON),
        ref other => panic!("expected float4 distinct estimate, got {other:?}"),
    }

    let second = rows
        .iter()
        .find(|row| row.values[1] == Datum::Int2(2))
        .expect("column 2 statistics");
    match second.values[3] {
        Datum::Float4(fraction) => assert!((fraction - 0.25).abs() < 1e-6),
        ref other => panic!("expected float4 null fraction, got {other:?}"),
    }
    let mcv = match &second.values[9] {
        Datum::Text(text) => text.clone(),
        other => panic!("expected MCV text, got {other:?}"),
    };
    assert!(mcv.contains('a'));
    assert!(mcv.contains('b'));
    store.close().expect("close");
}

#[test]
fn analyze_statistics_survive_reopen() {
    let root = TempRoot::new("analyze_reopen");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "analyzed_reopen");
    store
        .analyze_relation(relation, &sample())
        .expect("analyze");
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(store.catalog().aux_rows(PG_STATISTIC_RELATION).count(), 2);
    store.close().expect("close");
}

#[test]
fn analyze_replaces_previous_statistics() {
    let root = TempRoot::new("analyze_replace");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "analyzed_twice");
    store
        .analyze_relation(relation, &sample())
        .expect("analyze");
    let narrow = vec![vec![Datum::Int4(7)]];
    store
        .analyze_relation(relation, &narrow)
        .expect("reanalyze");
    let rows: Vec<_> = store.catalog().aux_rows(PG_STATISTIC_RELATION).collect();
    assert_eq!(rows.len(), 1);
    match rows[0].values[5] {
        Datum::Float4(distinct) => assert!((distinct - 1.0).abs() < f32::EPSILON),
        ref other => panic!("expected float4 distinct estimate, got {other:?}"),
    }
    store.close().expect("close");
}

#[test]
fn analyze_rejects_system_relations() {
    let root = TempRoot::new("analyze_system");
    let mut store = create_store(&root);
    let error = store
        .analyze_relation(PG_CLASS_RELATION, &sample())
        .unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// pg_attrdef projection
// ---------------------------------------------------------------------------

#[test]
fn attrdef_is_projected_onto_attributes_after_reopen() {
    let root = TempRoot::new("attrdef_projection");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "attrdef_target");
    store
        .add_attribute(
            relation,
            Attribute::new("value", Oid::new(23), 1)
                .expect("attribute")
                .with_default("42"),
        )
        .expect("add attribute");
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(
        store
            .catalog()
            .attribute(relation, "value")
            .unwrap()
            .default_expr
            .as_deref(),
        Some("42")
    );
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 1);
    let pg_attribute = SYSTEM_RELATIONS
        .iter()
        .find(|relation| relation.oid == PG_ATTRIBUTE_RELATION)
        .expect("pg_attribute");
    assert!(
        !pg_attribute
            .columns
            .iter()
            .any(|column| column.name == "attdef")
    );
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// pg_auth_members
// ---------------------------------------------------------------------------

#[test]
fn pg_auth_members_is_a_real_relation() {
    let root = TempRoot::new("auth_members_relation");
    let mut store = create_store(&root);
    assert!(
        store
            .catalog()
            .relation_by_oid(PG_AUTH_MEMBERS_RELATION)
            .is_ok()
    );
    let group = Oid::new(32_000);
    let alice = Oid::new(32_001);
    add_role(&mut store, group, "member_group");
    add_role(&mut store, alice, "member_alice");
    let baseline = store.catalog().auth_members().count();
    store.grant_role(group, alice).expect("grant role");
    assert_eq!(store.catalog().auth_members().count(), baseline + 1);
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(store.catalog().auth_members().count(), baseline + 1);
    assert!(store.catalog().auth_member(group, alice).is_some());
    store.close().expect("close");
}

#[test]
fn pg_auth_members_revoke_persists() {
    let root = TempRoot::new("auth_members_revoke");
    let mut store = create_store(&root);
    let group = Oid::new(32_010);
    let alice = Oid::new(32_011);
    add_role(&mut store, group, "revoke_group");
    add_role(&mut store, alice, "revoke_alice");
    let baseline = store.catalog().auth_members().count();
    store.grant_role(group, alice).expect("grant role");
    store.revoke_role(group, alice).expect("revoke role");
    assert!(store.catalog().auth_member(group, alice).is_none());
    assert_eq!(store.catalog().auth_members().count(), baseline);
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().auth_member(group, alice).is_none());
    assert_eq!(store.catalog().auth_members().count(), baseline);
    assert!(!store.catalog().effective_roles(alice).contains(&group));
    store.close().expect("close");
}

#[test]
fn pg_auth_members_rejects_a_cycle_without_writing() {
    let root = TempRoot::new("auth_members_cycle");
    let mut store = create_store(&root);
    let group = Oid::new(32_020);
    let alice = Oid::new(32_021);
    add_role(&mut store, group, "cycle_group");
    add_role(&mut store, alice, "cycle_alice");
    let baseline = store.catalog().auth_members().count();
    store.grant_role(group, alice).expect("grant role");
    let error = store.grant_role(alice, group).unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    assert_eq!(store.catalog().auth_members().count(), baseline + 1);
    store.close().expect("close");
}

#[test]
fn acl_checks_follow_persisted_membership() {
    let root = TempRoot::new("acl_auth_members");
    let mut store = create_store(&root);
    let group = Oid::new(32_030);
    let alice = Oid::new(32_031);
    add_role(&mut store, group, "acl_group");
    add_role(&mut store, alice, "acl_alice");
    let relation = create_relation(&mut store, "member_acl_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, group, object, select())
        .expect("grant privilege");
    store.grant_role(group, alice).expect("grant role");
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.revoke_role(group, alice).expect("revoke role");
    assert!(
        !store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");
}
