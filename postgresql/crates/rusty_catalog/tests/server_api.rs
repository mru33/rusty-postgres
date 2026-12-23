//! Integration tests for the server-facing catalog API, per-catalog
//! invalidation, system indexes, ACLs and the auxiliary catalogs.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    AUX_CATALOGS, Attribute, AuxRow, BOOTSTRAP_SUPERUSER, BTREE_AM, CatalogError, CatalogStore,
    DdlKind, DdlPayload, FunctionEntry, IndexEntry, Namespace, ObjectAddress, Oid,
    PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION,
    PG_DATABASE_RELATION, PG_NAMESPACE_RELATION, PG_PROC_RELATION, PUBLIC, PUBLIC_NAMESPACE,
    Privilege, Privileges, RelKind, RoleEntry, SYSTEM_INDEXES, SYSTEM_RELATIONS, TypeCategory,
    TypeEntry, aux_catalog, oid_datum,
};
use rusty_types::Datum;
use rusty_types::oid as pg_types;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rusty_catalog_api_{tag}_{}_{}",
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

/// Builds a syntactically valid row for an auxiliary catalog.
fn aux_values(catalog: Oid, seed: u32) -> Vec<Datum> {
    let definition = SYSTEM_RELATIONS
        .iter()
        .find(|relation| relation.oid == catalog)
        .expect("system relation");
    let key_columns = aux_catalog(catalog).expect("aux catalog").key_columns;
    definition
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            if column.type_oid == Oid::new(pg_types::OID_OID) {
                let value = if key_columns.contains(&index) {
                    seed
                } else {
                    seed + 1
                };
                oid_datum(Oid::new(value))
            } else if column.type_oid == Oid::new(pg_types::OID_INT2) {
                Datum::Int2(1)
            } else if column.type_oid == Oid::new(pg_types::OID_INT4) {
                Datum::Int4(1)
            } else if column.type_oid == Oid::new(pg_types::OID_BOOL) {
                Datum::Bool(true)
            } else if column.type_oid == Oid::new(pg_types::OID_FLOAT4) {
                Datum::Float4(0.5)
            } else if column.type_oid == Oid::new(pg_types::OID_BYTEA) {
                Datum::Bytea(vec![1, 2, 3])
            } else {
                Datum::Text(format!("value_{index}_{seed}"))
            }
        })
        .collect()
}

fn aux_key(catalog: Oid, values: &[Datum]) -> Vec<Datum> {
    aux_catalog(catalog)
        .expect("aux catalog")
        .key_columns
        .iter()
        .map(|index| values[*index].clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Auxiliary catalogs
// ---------------------------------------------------------------------------

#[test]
fn every_aux_catalog_persists_and_reopens() {
    let root = TempRoot::new("aux_all");
    let mut store = create_store(&root);
    let mut seeded = Vec::new();
    for (position, aux) in AUX_CATALOGS.iter().enumerate() {
        // pg_attrdef is tied to real attributes and has its own test.
        if aux.oid == PG_ATTRDEF_RELATION {
            continue;
        }
        let seed = 40_000 + u32::try_from(position).unwrap();
        let values = aux_values(aux.oid, seed);
        let baseline = store.catalog().aux_rows(aux.oid).count();
        store
            .add_aux_row(AuxRow::new(aux.oid, values.clone()).expect("aux row"))
            .expect("add aux row");
        seeded.push((aux.oid, values, baseline));
        assert_eq!(
            store.catalog().aux_rows(aux.oid).count(),
            baseline + 1,
            "{}",
            aux.name
        );
    }
    store.close().expect("close");

    let store = open_store(&root);
    for (catalog, values, baseline) in seeded {
        assert_eq!(store.catalog().aux_rows(catalog).count(), baseline + 1);
        let key = aux_key(catalog, &values);
        assert!(store.catalog().aux_row(catalog, &key).is_ok());
    }
    assert!(store.next_oid() > Oid::new(40_000));
    store.close().expect("close");
}

#[test]
fn attribute_default_creates_and_removes_an_attrdef_row() {
    let root = TempRoot::new("attrdef");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "with_default");
    store
        .add_attribute(
            relation,
            Attribute::new("value", Oid::new(23), 1)
                .unwrap()
                .with_default("42"),
        )
        .expect("add attribute");
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 1);
    store.close().expect("close");

    let mut store = open_store(&root);
    let rows: Vec<_> = store.catalog().aux_rows(PG_ATTRDEF_RELATION).collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].values[1], oid_datum(relation));
    assert_eq!(rows[0].values[2], Datum::Int2(1));
    assert_eq!(rows[0].values[3], Datum::Text("42".into()));
    store.drop_attribute(relation, 1).expect("drop attribute");
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 0);
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 0);
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Invalidation
// ---------------------------------------------------------------------------

#[test]
fn selective_invalidation_keeps_unrelated_cache_entries() {
    let root = TempRoot::new("invalidate_selective");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "cache_target");
    store
        .add_attribute(relation, Attribute::new("a", Oid::new(23), 1).unwrap())
        .expect("add a");
    store
        .add_attribute(relation, Attribute::new("b", Oid::new(23), 2).unwrap())
        .expect("add b");
    store.cached_attribute(relation, 1).expect("cache 1");
    store.cached_attribute(relation, 2).expect("cache 2");
    assert_eq!(store.cache_stats().entries, 2);

    store.drop_attribute(relation, 1).expect("drop 1");
    assert_eq!(store.cache_stats().entries, 1);
    store.cached_attribute(relation, 2).expect("cache 2 hit");
    assert_eq!(store.cache_stats().hits, 1);
    store.close().expect("close");
}

#[test]
fn generation_fast_path_tracks_the_header() {
    let root = TempRoot::new("invalidate_generation");
    let mut store = create_store(&root);
    let before = store.cache_stats().generation;
    store
        .create_namespace("generation_app", BOOTSTRAP_SUPERUSER)
        .expect("create namespace");
    assert!(store.cache_stats().generation > before);
    assert_eq!(store.cache_stats().generation, store.generation());
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// System indexes
// ---------------------------------------------------------------------------

#[test]
fn system_index_metadata_is_bootstrapped() {
    let root = TempRoot::new("index_meta");
    let store = create_store(&root);
    assert!(SYSTEM_INDEXES.len() >= 10);
    for index in SYSTEM_INDEXES {
        let entry = store
            .catalog()
            .index_by_oid(index.oid)
            .unwrap_or_else(|_| panic!("missing {}", index.name));
        assert_eq!(entry.name, index.name);
        assert_eq!(entry.relation, index.relation);
        assert_eq!(entry.access_method, BTREE_AM);
        assert!(entry.valid);
    }
    store.close().expect("close");
}

#[test]
fn index_lookup_pg_class_oid_index() {
    let root = TempRoot::new("index_class");
    let store = create_store(&root);
    let found = store
        .catalog()
        .lookup_by_index("pg_class_oid_index", &[oid_datum(PG_CLASS_RELATION)])
        .expect("lookup");
    assert_eq!(
        found,
        vec![ObjectAddress::new(PG_CLASS_RELATION, PG_CLASS_RELATION)]
    );
    store.close().expect("close");
}

#[test]
fn index_lookup_pg_namespace_nspname_index() {
    let root = TempRoot::new("index_namespace");
    let store = create_store(&root);
    let found = store
        .catalog()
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
fn index_lookup_pg_attribute_relid_attnum_index() {
    let root = TempRoot::new("index_attribute");
    let store = create_store(&root);
    let found = store
        .catalog()
        .lookup_by_index(
            "pg_attribute_relid_attnum_index",
            &[oid_datum(PG_CLASS_RELATION), Datum::Int2(2)],
        )
        .expect("lookup");
    assert_eq!(
        found,
        vec![ObjectAddress::with_sub_id(
            PG_ATTRIBUTE_RELATION,
            PG_CLASS_RELATION,
            2
        )]
    );
    store.close().expect("close");
}

#[test]
fn index_lookup_pg_depend_depender_index() {
    let root = TempRoot::new("index_depend");
    let store = create_store(&root);
    let found = store
        .catalog()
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
fn index_lookup_rejects_a_malformed_key() {
    let root = TempRoot::new("index_bad_key");
    let store = create_store(&root);
    let error = store
        .catalog()
        .lookup_by_index("pg_class_oid_index", &[Datum::Text("nope".into())])
        .unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    let error = store
        .catalog()
        .lookup_by_index("pg_class_oid_index", &[])
        .unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Loader API and snapshot handles
// ---------------------------------------------------------------------------

#[test]
fn load_catalog_returns_the_full_catalog() {
    let root = TempRoot::new("load_catalog");
    let store = create_store(&root);
    let catalog = store.load_catalog();
    assert_eq!(catalog.namespaces().count(), 4);
    assert_eq!(catalog.relations().count(), SYSTEM_RELATIONS.len());
    assert!(catalog.relation("pg_class").is_ok());
    assert!(catalog.type_entry("int4").is_ok());
    assert!(catalog.role("postgres").is_ok());
    store.close().expect("close");
}

#[test]
fn load_catalog_is_an_independent_copy() {
    let root = TempRoot::new("load_catalog_copy");
    let store = create_store(&root);
    let mut copy = store.load_catalog();
    let before = copy.namespaces().count();
    copy.add_namespace(Namespace::new(Oid::new(31_000), "copy_only", BOOTSTRAP_SUPERUSER).unwrap())
        .expect("add namespace");
    assert_eq!(copy.namespaces().count(), before + 1);
    assert_eq!(store.catalog().namespaces().count(), before);
    store.close().expect("close");
}

#[test]
fn snapshot_handle_is_stable_while_ddl_runs() {
    let root = TempRoot::new("snapshot_stable");
    let mut store = create_store(&root);
    let handle = store.snapshot_handle();
    let generation = handle.generation();
    create_relation(&mut store, "after_snapshot");
    assert!(handle.catalog().relation("after_snapshot").is_err());
    assert_eq!(handle.generation(), generation);
    store.close().expect("close");
}

#[test]
fn snapshot_handle_generation_advances_after_ddl() {
    let root = TempRoot::new("snapshot_generation");
    let mut store = create_store(&root);
    let handle = store.snapshot_handle();
    create_relation(&mut store, "newer_snapshot");
    let fresh = store.snapshot_handle();
    assert!(fresh.generation() > handle.generation());
    assert!(fresh.catalog().relation("newer_snapshot").is_ok());
    store.close().expect("close");
}

#[test]
fn apply_ddl_creates_and_drops_objects() {
    let root = TempRoot::new("apply_ddl");
    let mut store = create_store(&root);
    let namespace = store
        .apply_ddl(
            DdlKind::CreateNamespace,
            DdlPayload::Namespace("ddl_app".into(), BOOTSTRAP_SUPERUSER),
        )
        .expect("create namespace");
    let relation = store
        .apply_ddl(
            DdlKind::CreateRelation,
            DdlPayload::Relation(
                namespace,
                "ddl_table".into(),
                RelKind::Table,
                BOOTSTRAP_SUPERUSER,
            ),
        )
        .expect("create relation");
    store
        .apply_ddl(
            DdlKind::AddAttribute,
            DdlPayload::Attribute(relation, Attribute::new("id", Oid::new(23), 1).unwrap()),
        )
        .expect("add attribute");
    store
        .apply_ddl(
            DdlKind::DropAttribute,
            DdlPayload::DropAttribute(relation, 1),
        )
        .expect("drop attribute");
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(store.catalog().relation_in(namespace, "ddl_table").is_ok());
    assert!(
        store
            .catalog()
            .attribute_by_number(relation, 1)
            .unwrap()
            .dropped
    );
    store
        .apply_ddl(DdlKind::DropRelation, DdlPayload::DropRelation(relation))
        .expect("drop relation");
    assert!(store.catalog().relation_by_oid(relation).is_err());
    store.close().expect("close");
}

#[test]
fn apply_ddl_rejects_a_mismatched_payload() {
    let root = TempRoot::new("apply_ddl_bad");
    let mut store = create_store(&root);
    let error = store
        .apply_ddl(
            DdlKind::CreateNamespace,
            DdlPayload::DropRelation(Oid::new(1)),
        )
        .unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// ACLs
// ---------------------------------------------------------------------------

#[test]
fn acl_grant_and_revoke_on_relation() {
    let root = TempRoot::new("acl_relation");
    let mut store = create_store(&root);
    let alice = Oid::new(20_100);
    add_role(&mut store, alice, "alice");
    let relation = create_relation(&mut store, "acl_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    assert!(
        !store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, alice, object, select())
        .expect("grant");
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    assert!(
        !store
            .catalog()
            .has_privilege(alice, object, Privilege::Insert)
            .unwrap()
    );
    store
        .revoke_privilege(alice, object, select())
        .expect("revoke");
    assert!(
        !store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_public_grant_applies_to_every_role() {
    let root = TempRoot::new("acl_public");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "public_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, PUBLIC, object, select())
        .expect("grant public");
    assert!(
        store
            .catalog()
            .has_privilege(Oid::new(99_999), object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_role_membership_inheritance() {
    let root = TempRoot::new("acl_membership");
    let mut store = create_store(&root);
    let group = Oid::new(20_101);
    let alice = Oid::new(20_102);
    let bob = Oid::new(20_103);
    add_role(&mut store, group, "readers");
    add_role(&mut store, alice, "alice");
    add_role(&mut store, bob, "bob");
    store.grant_role(group, alice).expect("grant membership");

    let relation = create_relation(&mut store, "membership_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, group, object, select())
        .expect("grant to group");

    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    assert!(
        !store
            .catalog()
            .has_privilege(bob, object, Privilege::Select)
            .unwrap()
    );
    store.revoke_role(group, alice).expect("revoke membership");
    assert!(
        !store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_membership_cycles_are_rejected() {
    let root = TempRoot::new("acl_cycle");
    let mut store = create_store(&root);
    let group = Oid::new(20_104);
    let alice = Oid::new(20_105);
    add_role(&mut store, group, "cycle_group");
    add_role(&mut store, alice, "cycle_alice");
    store.grant_role(group, alice).expect("grant membership");
    let error = store.grant_role(alice, group).unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    let error = store.grant_role(alice, alice).unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    store.close().expect("close");
}

#[test]
fn acl_owner_and_superuser_always_pass() {
    let root = TempRoot::new("acl_owner");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "owner_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    assert!(
        store
            .catalog()
            .has_privilege(BOOTSTRAP_SUPERUSER, object, Privilege::Delete)
            .unwrap()
    );
    let superuser = Oid::new(20_106);
    store
        .add_role(
            RoleEntry::new(superuser, "root")
                .unwrap()
                .with_superuser(true),
        )
        .expect("add superuser");
    assert!(
        store
            .catalog()
            .has_privilege(superuser, object, Privilege::Delete)
            .unwrap()
    );
    let plain = Oid::new(20_107);
    add_role(&mut store, plain, "plain");
    assert!(
        !store
            .catalog()
            .has_privilege(plain, object, Privilege::Delete)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_on_relation_persists() {
    let root = TempRoot::new("acl_persist_class");
    let mut store = create_store(&root);
    let alice = Oid::new(20_110);
    add_role(&mut store, alice, "persist_alice");
    let relation = create_relation(&mut store, "persist_target");
    let object = ObjectAddress::new(PG_CLASS_RELATION, relation);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, alice, object, select())
        .expect("grant");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    assert!(
        !store
            .catalog()
            .relation_by_oid(relation)
            .unwrap()
            .acl
            .is_empty()
    );
    store.close().expect("close");
}

#[test]
fn acl_on_namespace_persists() {
    let root = TempRoot::new("acl_persist_nsp");
    let mut store = create_store(&root);
    let alice = Oid::new(20_111);
    add_role(&mut store, alice, "nsp_alice");
    let object = ObjectAddress::new(PG_NAMESPACE_RELATION, PG_CATALOG_NAMESPACE);
    store
        .grant_privilege(
            BOOTSTRAP_SUPERUSER,
            alice,
            object,
            Privileges::from_bits(Privilege::Usage.bit()),
        )
        .expect("grant");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Usage)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_on_attribute_persists() {
    let root = TempRoot::new("acl_persist_att");
    let mut store = create_store(&root);
    let alice = Oid::new(20_112);
    add_role(&mut store, alice, "att_alice");
    let relation = create_relation(&mut store, "att_target");
    store
        .add_attribute(relation, Attribute::new("secret", Oid::new(25), 1).unwrap())
        .expect("add attribute");
    let object = ObjectAddress::with_sub_id(PG_ATTRIBUTE_RELATION, relation, 1);
    store
        .grant_privilege(BOOTSTRAP_SUPERUSER, alice, object, select())
        .expect("grant");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Select)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_on_database_persists() {
    let root = TempRoot::new("acl_persist_db");
    let mut store = create_store(&root);
    let alice = Oid::new(20_113);
    add_role(&mut store, alice, "db_alice");
    let database = store
        .create_database("acl_db", BOOTSTRAP_SUPERUSER)
        .expect("create database");
    let object = ObjectAddress::new(PG_DATABASE_RELATION, database);
    store
        .grant_privilege(
            BOOTSTRAP_SUPERUSER,
            alice,
            object,
            Privileges::from_bits(Privilege::Connect.bit()),
        )
        .expect("grant");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Connect)
            .unwrap()
    );
    store.close().expect("close");
}

#[test]
fn acl_on_function_persists() {
    let root = TempRoot::new("acl_persist_proc");
    let mut store = create_store(&root);
    let alice = Oid::new(20_114);
    add_role(&mut store, alice, "proc_alice");
    let function_oid = store.allocate_oid().expect("function oid");
    store
        .add_function(
            FunctionEntry::new(
                function_oid,
                "acl_function",
                PG_CATALOG_NAMESPACE,
                BOOTSTRAP_SUPERUSER,
                vec![Oid::new(23)],
                Oid::new(23),
                "acl_function_impl",
            )
            .unwrap(),
        )
        .expect("add function");
    let object = ObjectAddress::new(PG_PROC_RELATION, function_oid);
    store
        .grant_privilege(
            BOOTSTRAP_SUPERUSER,
            alice,
            object,
            Privileges::from_bits(Privilege::Execute.bit()),
        )
        .expect("grant");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .has_privilege(alice, object, Privilege::Execute)
            .unwrap()
    );
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Roles and remaining columns
// ---------------------------------------------------------------------------

#[test]
fn role_password_roundtrips() {
    let root = TempRoot::new("role_password");
    let mut store = create_store(&root);
    let role_oid = store.allocate_oid().expect("role oid");
    let password = "SCRAM-SHA-256$4096:c2FsdA==$c3RvcmVk";
    store
        .add_role(
            RoleEntry::new(role_oid, "secret_user")
                .unwrap()
                .with_password(password),
        )
        .expect("add role");
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(
        store
            .catalog()
            .role_by_oid(role_oid)
            .unwrap()
            .password
            .as_deref(),
        Some(password)
    );
    store.close().expect("close");
}

#[test]
fn role_membership_persists() {
    let root = TempRoot::new("role_membership");
    let mut store = create_store(&root);
    let group = Oid::new(20_120);
    let alice = Oid::new(20_121);
    add_role(&mut store, group, "persist_group");
    add_role(&mut store, alice, "persist_member");
    store.grant_role(group, alice).expect("grant role");
    store.close().expect("close");

    let store = open_store(&root);
    assert!(
        store
            .catalog()
            .auth_members()
            .any(|entry| entry.role == group && entry.member == alice)
    );
    assert!(store.catalog().effective_roles(alice).contains(&group));
    store.close().expect("close");
}

#[test]
fn pg_index_extra_columns_roundtrip() {
    let root = TempRoot::new("index_extra");
    let mut store = create_store(&root);
    let relation = create_relation(&mut store, "index_target");
    let index_oid = store.allocate_oid().expect("index oid");
    store
        .add_index(
            IndexEntry::new(
                index_oid,
                "extra_index",
                PUBLIC_NAMESPACE,
                relation,
                BTREE_AM,
            )
            .unwrap()
            .with_clustered(true)
            .with_valid(false),
        )
        .expect("add index");
    store.close().expect("close");

    let store = open_store(&root);
    let entry = store.catalog().index_by_oid(index_oid).unwrap();
    assert!(entry.clustered);
    assert!(!entry.valid);
    store.close().expect("close");
}

#[test]
fn type_and_database_names_still_resolve_after_reopen() {
    let root = TempRoot::new("names");
    let mut store = create_store(&root);
    let type_oid = store.allocate_oid().expect("type oid");
    store
        .add_type(
            TypeEntry::new(
                type_oid,
                "custom_kind",
                PG_CATALOG_NAMESPACE,
                4,
                true,
                TypeCategory::User,
            )
            .unwrap(),
        )
        .expect("add type");
    store.close().expect("close");

    let store = open_store(&root);
    assert_eq!(
        store.catalog().type_entry("CUSTOM_KIND").unwrap().oid,
        type_oid
    );
    assert_eq!(
        store.catalog().type_by_oid(Oid::new(23)).unwrap().name,
        "int4"
    );
    assert!(store.catalog().database("TEMPLATE1").is_ok());
    assert!(store.catalog().relation("PG_TYPE").is_ok());
    store.close().expect("close");
}
