//! Integration tests for the durable catalog store.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, CatalogError, CatalogStore, ConstraintEntry, ConstraintKind,
    Dependency, DependencyKind, FIRST_NORMAL_OBJECT_ID, FunctionEntry, HEAP_AM, IndexEntry,
    ObjectAddress, Oid, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION, PG_NAMESPACE_RELATION,
    PG_TYPE_RELATION, PUBLIC_NAMESPACE, RelKind, RoleEntry, SYSTEM_RELATIONS, TypeCategory,
    TypeEntry, Volatility,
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

fn reopen(root: &Path) -> CatalogStore {
    CatalogStore::open(root).expect("reopen catalog store")
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

#[test]
fn create_writes_header_and_bootstrap_rows() {
    let root = TempRoot::new("create");
    let store = CatalogStore::create(root.path()).expect("create store");
    assert!(root.path().join("catalog.meta").exists());
    assert_eq!(store.generation(), 1);
    assert_eq!(store.next_oid(), FIRST_NORMAL_OBJECT_ID);
    assert_eq!(store.catalog().namespaces().count(), 4);
    assert_eq!(store.catalog().relations().count(), SYSTEM_RELATIONS.len());
    assert!(store.catalog().type_by_oid(Oid::new(23)).is_ok());
    assert_eq!(store.access_methods().len(), 5);
    store.close().expect("close store");
}

#[test]
fn bootstrap_creates_one_heap_file_per_system_relation() {
    let root = TempRoot::new("heap_files");
    let store = CatalogStore::create(root.path()).expect("create store");
    for definition in SYSTEM_RELATIONS {
        assert!(
            store.relation_path(definition.oid).exists(),
            "missing heap file for {}",
            definition.name
        );
    }
    store.close().expect("close store");
}

#[test]
fn reopen_roundtrip_preserves_bootstrap_entries() {
    let root = TempRoot::new("roundtrip");
    let store = CatalogStore::create(root.path()).expect("create store");
    let generation = store.generation();
    drop(store);

    let store = reopen(root.path());
    assert_eq!(store.generation(), generation);
    assert_eq!(
        store.catalog().namespace("pg_catalog").unwrap().oid,
        PG_CATALOG_NAMESPACE
    );
    assert_eq!(
        store.catalog().relation("pg_class").unwrap().oid,
        PG_CLASS_RELATION
    );
    assert_eq!(
        store.catalog().type_entry("int4").unwrap().oid,
        Oid::new(23)
    );
    assert_eq!(
        store.catalog().database("postgres").unwrap().name,
        "postgres"
    );
    assert!(store.catalog().role("postgres").unwrap().superuser);
    assert_eq!(
        store.access_methods().get(&HEAP_AM).map(String::as_str),
        Some("heap")
    );
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// Relations and attributes
// ---------------------------------------------------------------------------

#[test]
fn create_relation_persists() {
    let root = TempRoot::new("create_rel");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "Users",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    assert!(oid >= FIRST_NORMAL_OBJECT_ID);
    assert!(store.catalog().relation("users").is_ok());
    store.close().expect("close store");

    let store = reopen(root.path());
    assert_eq!(store.catalog().relation("users").unwrap().oid, oid);
    assert_eq!(
        store.catalog().relation_by_oid(oid).unwrap().namespace,
        PUBLIC_NAMESPACE
    );
    store.close().expect("close store");
}

#[test]
fn drop_relation_persists_and_removes_dependent_rows() {
    let root = TempRoot::new("drop_rel");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "scratch",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    store
        .add_attribute(oid, Attribute::new("id", Oid::new(23), 1).unwrap())
        .expect("add attribute");
    store.drop_relation(oid).expect("drop relation");
    assert!(store.catalog().relation_by_oid(oid).is_err());
    assert_eq!(store.catalog().relations().count(), SYSTEM_RELATIONS.len());
    store.close().expect("close store");

    let store = reopen(root.path());
    assert!(store.catalog().relation_by_oid(oid).is_err());
    assert!(store.catalog().relation("scratch").is_err());
    assert_eq!(store.catalog().relations().count(), SYSTEM_RELATIONS.len());
    store.close().expect("close store");
}

#[test]
fn attribute_add_persists() {
    let root = TempRoot::new("attr_add");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "people",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    store
        .add_attribute(
            relation,
            Attribute::new("id", Oid::new(23), 1)
                .unwrap()
                .with_not_null(true)
                .with_typmod(0),
        )
        .expect("add id");
    store
        .add_attribute(
            relation,
            Attribute::new("email", Oid::new(25), 2)
                .unwrap()
                .with_default("'unknown'"),
        )
        .expect("add email");
    store.close().expect("close store");

    let store = reopen(root.path());
    let id = store.catalog().attribute(relation, "id").unwrap();
    assert!(id.not_null);
    assert_eq!(id.typmod, 0);
    let email = store.catalog().attribute(relation, "email").unwrap();
    assert_eq!(email.default_expr.as_deref(), Some("'unknown'"));
    store.close().expect("close store");
}

#[test]
fn attribute_drop_persists_as_a_tombstone() {
    let root = TempRoot::new("attr_drop");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "people",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    store
        .add_attribute(relation, Attribute::new("id", Oid::new(23), 1).unwrap())
        .expect("add id");
    store
        .add_attribute(relation, Attribute::new("nick", Oid::new(25), 2).unwrap())
        .expect("add nick");
    store.drop_attribute(relation, 2).expect("drop attribute");
    store.close().expect("close store");

    let store = reopen(root.path());
    assert!(store.catalog().attribute(relation, "nick").is_err());
    assert!(
        store
            .catalog()
            .attribute_by_number(relation, 2)
            .unwrap()
            .dropped
    );
    assert_eq!(
        store
            .catalog()
            .relation_by_oid(relation)
            .unwrap()
            .visible_attributes()
            .count(),
        1
    );
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// Indexes, constraints, dependencies
// ---------------------------------------------------------------------------

#[test]
fn index_rows_persist() {
    let root = TempRoot::new("index");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "orders",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    let index_oid = store.allocate_oid().expect("index oid");
    let index = IndexEntry::new(
        index_oid,
        "orders_pkey_idx",
        PUBLIC_NAMESPACE,
        relation,
        Oid::new(403),
    )
    .unwrap()
    .with_unique(true)
    .with_primary(true)
    .with_columns(vec![1])
    .with_predicate("id > 0");
    store.add_index(index).expect("add index");
    store.close().expect("close store");

    let store = reopen(root.path());
    let index = store.catalog().index_by_oid(index_oid).unwrap();
    assert!(index.unique);
    assert!(index.primary);
    assert_eq!(index.columns, vec![1]);
    assert_eq!(index.predicate.as_deref(), Some("id > 0"));
    store.close().expect("close store");
}

#[test]
fn constraint_rows_persist() {
    let root = TempRoot::new("constraint");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "orders",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    let constraint_oid = store.allocate_oid().expect("constraint oid");
    let constraint = ConstraintEntry::new(
        constraint_oid,
        "orders_pkey",
        PUBLIC_NAMESPACE,
        relation,
        ConstraintKind::PrimaryKey,
    )
    .unwrap()
    .with_columns(vec![1, 2]);
    store.add_constraint(constraint).expect("add constraint");
    store.close().expect("close store");

    let store = reopen(root.path());
    let constraint = store.catalog().constraint_by_oid(constraint_oid).unwrap();
    assert_eq!(constraint.columns, vec![1, 2]);
    assert_eq!(constraint.kind, ConstraintKind::PrimaryKey);
    store.close().expect("close store");
}

#[test]
fn dependency_rows_persist() {
    let root = TempRoot::new("dependency");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let relation = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "dep_target",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    let dependent = ObjectAddress::new(PG_CLASS_RELATION, relation);
    let referenced = ObjectAddress::new(PG_NAMESPACE_RELATION, PUBLIC_NAMESPACE);
    store
        .add_dependency(Dependency::new(dependent, referenced, DependencyKind::Auto))
        .expect("add dependency");
    store.close().expect("close store");

    let store = reopen(root.path());
    assert!(store.catalog().has_dependency(dependent, referenced));
    assert!(
        store
            .catalog()
            .dependencies_of(dependent)
            .any(|entry| entry.kind == DependencyKind::Auto)
    );
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// OID allocation
// ---------------------------------------------------------------------------

#[test]
fn oid_allocation_persists_across_restarts() {
    let root = TempRoot::new("oid_alloc");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let first = store.allocate_oid().expect("first oid");
    let second = store.allocate_oid().expect("second oid");
    assert!(second > first);
    store.close().expect("close store");

    let mut store = reopen(root.path());
    let third = store.allocate_oid().expect("third oid");
    assert!(third > second);
    assert_eq!(store.next_oid(), third.next());
    store.close().expect("close store");
}

#[test]
fn ddl_oid_allocation_persists_across_restarts() {
    let root = TempRoot::new("ddl_oid");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let first = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "first",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create first");
    store.close().expect("close store");

    let mut store = reopen(root.path());
    let second = store
        .create_relation(
            PUBLIC_NAMESPACE,
            "second",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create second");
    assert!(second > first);
    store.close().expect("close store");
}

#[test]
fn header_next_oid_survives_reopen() {
    let root = TempRoot::new("header_oid");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store.allocate_oid().expect("oid");
    let next = store.next_oid();
    store.close().expect("close store");

    let store = reopen(root.path());
    assert_eq!(store.next_oid(), next);
    assert!(next > oid);
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

#[test]
fn aborted_ddl_is_not_visible() {
    let root = TempRoot::new("abort");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let namespaces = store.catalog().namespaces().count();
    let generation = store.generation();
    {
        let mut transaction = store.transaction().expect("begin");
        transaction
            .create_namespace("aborted", BOOTSTRAP_SUPERUSER)
            .expect("stage namespace");
        transaction.abort().expect("abort");
    }
    assert_eq!(store.catalog().namespaces().count(), namespaces);
    assert!(store.catalog().namespace("aborted").is_err());
    assert_eq!(store.generation(), generation);
    store.close().expect("close store");

    let store = reopen(root.path());
    assert!(store.catalog().namespace("aborted").is_err());
    assert_eq!(store.catalog().namespaces().count(), namespaces);
    store.close().expect("close store");
}

#[test]
fn dropping_a_transaction_aborts_it() {
    let root = TempRoot::new("drop_tx");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let namespaces = store.catalog().namespaces().count();
    {
        let mut transaction = store.transaction().expect("begin");
        transaction
            .create_namespace("dropped", BOOTSTRAP_SUPERUSER)
            .expect("stage namespace");
    }
    assert!(store.catalog().namespace("dropped").is_err());
    assert_eq!(store.catalog().namespaces().count(), namespaces);
    store.close().expect("close store");
}

#[test]
fn failed_ddl_leaves_memory_unchanged() {
    let root = TempRoot::new("failed_ddl");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let namespaces = store.catalog().namespaces().count();
    let generation = store.generation();
    let error = store
        .create_namespace("public", BOOTSTRAP_SUPERUSER)
        .expect_err("duplicate namespace must fail");
    assert!(matches!(error, CatalogError::Duplicate(_)));
    assert_eq!(store.catalog().namespaces().count(), namespaces);
    assert_eq!(store.generation(), generation);
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// Cache and generation
// ---------------------------------------------------------------------------

#[test]
fn generation_bump_invalidates_the_cache() {
    let root = TempRoot::new("cache");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let generation = store.generation();
    let first = store.cached_relation(PG_CLASS_RELATION).expect("cached");
    assert_eq!(store.cache_stats().misses, 1);
    assert_eq!(store.cache_stats().entries, 1);
    let second = store.cached_relation(PG_CLASS_RELATION).expect("cached");
    assert_eq!(first, second);
    assert_eq!(store.cache_stats().hits, 1);

    store
        .create_namespace("app", BOOTSTRAP_SUPERUSER)
        .expect("create namespace");
    let bumped = store.generation();
    assert!(bumped > generation);
    assert_eq!(store.cache_stats().generation, bumped);
    assert_eq!(store.cache_stats().entries, 0);
    store.cached_relation(PG_CLASS_RELATION).expect("cached");
    assert_eq!(store.cache_stats().misses, 2);
    store.close().expect("close store");
}

#[test]
fn cache_generation_matches_header_after_reopen() {
    let root = TempRoot::new("cache_gen");
    let store = CatalogStore::create(root.path()).expect("create store");
    let generation = store.generation();
    store.close().expect("close store");

    let store = reopen(root.path());
    assert_eq!(store.cache_stats().generation, generation);
    assert_eq!(store.generation(), generation);
    store.close().expect("close store");
}

// ---------------------------------------------------------------------------
// Corruption
// ---------------------------------------------------------------------------

#[test]
fn corrupt_header_is_detected() {
    let root = TempRoot::new("corrupt_header");
    let store = CatalogStore::create(root.path()).expect("create store");
    store.close().expect("close store");

    let path = root.path().join("catalog.meta");
    let mut bytes = fs::read(&path).expect("read header");
    bytes[20] ^= 0xff;
    fs::write(&path, bytes).expect("write header");

    let error = CatalogStore::open(root.path()).expect_err("corrupt header must fail");
    assert!(matches!(error, CatalogError::Corrupt(_)), "{error}");
}

#[test]
fn corrupt_system_relation_is_detected() {
    let root = TempRoot::new("corrupt_heap");
    let store = CatalogStore::create(root.path()).expect("create store");
    let path = store.relation_path(PG_CLASS_RELATION);
    store.close().expect("close store");

    fs::write(&path, vec![0xffu8; 8192]).expect("corrupt heap file");
    let error = CatalogStore::open(root.path()).expect_err("corrupt heap must fail");
    assert!(
        matches!(error, CatalogError::Corrupt(_) | CatalogError::Storage(_)),
        "{error}"
    );
}

#[test]
fn truncated_system_relation_is_detected() {
    let root = TempRoot::new("truncated_heap");
    let store = CatalogStore::create(root.path()).expect("create store");
    let path = store.relation_path(PG_TYPE_RELATION);
    store.close().expect("close store");

    fs::write(&path, []).expect("truncate heap file");
    let error = CatalogStore::open(root.path()).expect_err("empty heap must fail");
    assert!(matches!(error, CatalogError::Corrupt(_)), "{error}");
}

// ---------------------------------------------------------------------------
// Name and entry roundtrips
// ---------------------------------------------------------------------------

#[test]
fn quoted_names_roundtrip() {
    let root = TempRoot::new("quoted");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store
        .create_namespace("\"App\"", BOOTSTRAP_SUPERUSER)
        .expect("create namespace");
    store.close().expect("close store");

    let store = reopen(root.path());
    assert_eq!(store.catalog().namespace("\"App\"").unwrap().oid, oid);
    assert!(store.catalog().namespace("app").is_err());
    store.close().expect("close store");
}

#[test]
fn function_rows_roundtrip() {
    let root = TempRoot::new("function");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store.allocate_oid().expect("function oid");
    let entry = FunctionEntry::new(
        oid,
        "add_one",
        PG_CATALOG_NAMESPACE,
        BOOTSTRAP_SUPERUSER,
        vec![Oid::new(23)],
        Oid::new(23),
        "add_one_impl",
    )
    .unwrap()
    .with_strict(true)
    .with_volatility(Volatility::Immutable);
    store.add_function(entry).expect("add function");
    store.close().expect("close store");

    let store = reopen(root.path());
    let entry = store
        .catalog()
        .find_function("add_one", &[Oid::new(23)])
        .unwrap();
    assert!(entry.strict);
    assert_eq!(entry.volatility, Volatility::Immutable);
    assert_eq!(entry.arg_types, vec![Oid::new(23)]);
    store.close().expect("close store");
}

#[test]
fn type_rows_roundtrip() {
    let root = TempRoot::new("type");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let oid = store.allocate_oid().expect("type oid");
    let array_oid = store.allocate_oid().expect("array oid");
    let entry = TypeEntry::new(
        oid,
        "custom",
        PG_CATALOG_NAMESPACE,
        8,
        true,
        TypeCategory::Numeric,
    )
    .unwrap()
    .with_array(array_oid);
    store.add_type(entry).expect("add type");
    store.close().expect("close store");

    let store = reopen(root.path());
    let entry = store.catalog().type_by_oid(oid).unwrap();
    assert_eq!(entry.name, "custom");
    assert_eq!(entry.array_oid, array_oid);
    assert_eq!(entry.category, TypeCategory::Numeric);
    assert!(entry.typbyval);
    store.close().expect("close store");
}

#[test]
fn database_and_role_rows_roundtrip() {
    let root = TempRoot::new("db_role");
    let mut store = CatalogStore::create(root.path()).expect("create store");
    let database = store
        .create_database("analytics", BOOTSTRAP_SUPERUSER)
        .expect("create database");
    let role_oid = store.allocate_oid().expect("role oid");
    store
        .add_role(
            RoleEntry::new(role_oid, "analyst")
                .unwrap()
                .with_login(true),
        )
        .expect("add role");
    store.close().expect("close store");

    let store = reopen(root.path());
    assert_eq!(store.catalog().database("analytics").unwrap().oid, database);
    assert!(store.catalog().role("analyst").unwrap().login);
    store.close().expect("close store");
}
