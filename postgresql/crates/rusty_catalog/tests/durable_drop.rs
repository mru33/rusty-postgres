//! Tests for durable drop planning and application.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, CATALOG_RMID, CatalogError, CatalogRecord, CatalogStore,
    Dependency, DependencyKind, DropBehavior, ObjectAddress, Oid, PG_ATTRDEF_RELATION,
    PG_AUTHID_RELATION, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION, PG_DATABASE_RELATION,
    PG_EXTENSION_RELATION, PUBLIC_NAMESPACE, RelKind, RoleEntry, oid_datum,
};
use rusty_wal::{DEFAULT_SEGMENT_SIZE, Lsn, TimelineId, WalReader};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A unique temporary directory removed on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rusty_catalog_ddrop_{tag}_{}_{}",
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

fn address(oid: Oid) -> ObjectAddress {
    ObjectAddress::new(PG_CLASS_RELATION, oid)
}

fn depend(store: &mut CatalogStore, dependent: Oid, referenced: Oid) {
    store
        .add_dependency(Dependency::new(
            address(dependent),
            address(referenced),
            DependencyKind::Normal,
        ))
        .expect("add dependency");
}

// ---------------------------------------------------------------------------
// Durable cascade and restrict
// ---------------------------------------------------------------------------

#[test]
fn durable_cascade_drops_all_objects() {
    let root = TempRoot::new("cascade");
    let mut store = create_store(&root);
    let parent = create_relation(&mut store, "cascade_parent");
    let child = create_relation(&mut store, "cascade_child");
    depend(&mut store, child, parent);

    let plan = store
        .plan_drop(address(parent), DropBehavior::Cascade)
        .expect("plan");
    assert!(plan.contains(address(parent)));
    assert!(plan.contains(address(child)));
    let report = store.apply_drop(&plan).expect("apply");
    assert!(report.dropped.contains(&address(parent)));
    assert!(store.catalog().relation_by_oid(parent).is_err());
    assert!(store.catalog().relation_by_oid(child).is_err());
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().relation_by_oid(parent).is_err());
    assert!(store.catalog().relation_by_oid(child).is_err());
    store.close().expect("close");
}

#[test]
fn restrict_leaves_no_rows() {
    let root = TempRoot::new("restrict");
    let mut store = create_store(&root);
    let parent = create_relation(&mut store, "restrict_parent");
    let child = create_relation(&mut store, "restrict_child");
    depend(&mut store, child, parent);
    let generation = store.generation();
    let relations = store.catalog().relations().count();
    let dependencies = store.catalog().dependency_rows().count();

    let error = store
        .plan_drop(address(parent), DropBehavior::Restrict)
        .expect_err("restrict must fail");
    assert!(matches!(error, CatalogError::Blocked { .. }), "{error}");
    assert_eq!(error.sqlstate(), "2BP01");
    assert_eq!(store.generation(), generation);
    assert_eq!(store.catalog().relations().count(), relations);
    assert_eq!(store.catalog().dependency_rows().count(), dependencies);
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().relation_by_oid(parent).is_ok());
    assert!(store.catalog().relation_by_oid(child).is_ok());
    store.close().expect("close");
}

#[test]
fn cascade_records_each_object_address_in_the_wal() {
    let root = TempRoot::new("wal_addresses");
    let mut store = create_store(&root);
    let parent = create_relation(&mut store, "wal_parent");
    let child = create_relation(&mut store, "wal_child");
    depend(&mut store, child, parent);
    let plan = store
        .plan_drop(address(parent), DropBehavior::Cascade)
        .expect("plan");
    store.apply_drop(&plan).expect("apply");
    let wal_dir = store.catalog_wal_dir();
    store.close().expect("close");

    let mut reader =
        WalReader::open(&wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO).unwrap();
    let mut addresses = Vec::new();
    while let Some(record) = reader.next_record().unwrap() {
        if record.rmid != CATALOG_RMID {
            continue;
        }
        if let CatalogRecord::DropObject { address } =
            CatalogRecord::decode(record.info, &record.payload).unwrap()
        {
            addresses.push(address);
        }
    }
    assert!(addresses.contains(&address(parent)));
    assert!(addresses.contains(&address(child)));
}

// ---------------------------------------------------------------------------
// Ownership
// ---------------------------------------------------------------------------

#[test]
fn ownership_denial_writes_nothing() {
    let root = TempRoot::new("owner_denied");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "owned_target");
    let alice = Oid::new(70_000);
    store
        .add_role(RoleEntry::new(alice, "drop_alice").expect("role"))
        .expect("add role");
    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    let generation = store.generation();
    let error = store.apply_drop_as(alice, &plan).expect_err("denied");
    assert!(
        matches!(error, CatalogError::PermissionDenied(_)),
        "{error}"
    );
    assert_eq!(error.sqlstate(), "42501");
    assert_eq!(store.generation(), generation);
    assert!(store.catalog().relation_by_oid(target).is_ok());
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().relation_by_oid(target).is_ok());
    store.close().expect("close");
}

#[test]
fn ownership_allows_the_owner_and_superusers() {
    let root = TempRoot::new("owner_allowed");
    let mut store = create_store(&root);
    let owner_target = create_relation(&mut store, "owner_target");
    let plan = store
        .plan_drop(address(owner_target), DropBehavior::Cascade)
        .expect("plan");
    store
        .apply_drop_as(BOOTSTRAP_SUPERUSER, &plan)
        .expect("owner allowed");

    let super_target = create_relation(&mut store, "super_target");
    let root_role = Oid::new(70_001);
    store
        .add_role(
            RoleEntry::new(root_role, "drop_root")
                .unwrap()
                .with_superuser(true),
        )
        .expect("add superuser");
    let plan = store
        .plan_drop(address(super_target), DropBehavior::Cascade)
        .expect("plan");
    store
        .apply_drop_as(root_role, &plan)
        .expect("superuser allowed");
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Invalidation
// ---------------------------------------------------------------------------

#[test]
fn invalidation_is_selective_on_drop() {
    let root = TempRoot::new("invalidate");
    let mut store = create_store(&root);
    let keep = create_relation(&mut store, "keep_cached");
    let target = create_relation(&mut store, "drop_cached");
    store.cached_relation(keep).expect("cache keep");
    store.cached_relation(target).expect("cache target");
    store
        .cached_namespace(PG_CATALOG_NAMESPACE)
        .expect("cache namespace");
    assert_eq!(store.cache_stats().entries, 3);

    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    store.apply_drop(&plan).expect("apply");
    assert_eq!(store.cache_stats().entries, 2);
    store.cached_relation(keep).expect("keep still cached");
    assert_eq!(store.cache_stats().hits, 1);
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Extensions and index maintenance
// ---------------------------------------------------------------------------

#[test]
fn extension_membership_blocks_a_durable_cascade() {
    let root = TempRoot::new("extension");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "ext_target");
    let member = create_relation(&mut store, "ext_member");
    let extension = ObjectAddress::new(PG_EXTENSION_RELATION, Oid::new(70_100));
    depend(&mut store, member, target);
    store
        .add_dependency(Dependency::new(
            address(member),
            extension,
            DependencyKind::Extension,
        ))
        .expect("add extension membership");

    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    assert!(!plan.contains(address(member)));
    assert_eq!(
        plan.blocked_by(address(member)),
        Some([extension].as_slice())
    );
    store.apply_drop(&plan).expect("apply");
    assert!(store.catalog().relation_by_oid(target).is_err());
    assert!(store.catalog().relation_by_oid(member).is_ok());
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().relation_by_oid(target).is_err());
    assert!(store.catalog().relation_by_oid(member).is_ok());
    store.close().expect("close");
}

#[test]
fn index_entries_are_removed_on_durable_drop() {
    let root = TempRoot::new("index_remove");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "indexed_drop");
    assert!(
        !store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(target)])
            .expect("lookup")
            .is_empty()
    );
    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    store.apply_drop(&plan).expect("apply");
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(target)])
            .expect("lookup")
            .is_empty()
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(
        store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(target)])
            .expect("lookup")
            .is_empty()
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Reopen consistency and shared objects
// ---------------------------------------------------------------------------

#[test]
fn reopen_is_consistent_after_a_complex_cascade() {
    let root = TempRoot::new("complex");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "complex_target");
    store
        .add_attribute(
            target,
            Attribute::new("value", Oid::new(23), 1)
                .unwrap()
                .with_default("7"),
        )
        .expect("add attribute");
    let index_oid = store.allocate_oid().expect("index oid");
    store
        .add_index(
            rusty_catalog::IndexEntry::new(
                index_oid,
                "complex_index",
                PUBLIC_NAMESPACE,
                target,
                rusty_catalog::BTREE_AM,
            )
            .unwrap()
            .with_columns(vec![1]),
        )
        .expect("add index");
    let constraint_oid = store.allocate_oid().expect("constraint oid");
    store
        .add_constraint(
            rusty_catalog::ConstraintEntry::new(
                constraint_oid,
                "complex_check",
                PUBLIC_NAMESPACE,
                target,
                rusty_catalog::ConstraintKind::Check,
            )
            .unwrap()
            .with_expression("value > 0"),
        )
        .expect("add constraint");
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 1);

    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    store.apply_drop(&plan).expect("apply");
    store.close().expect("close");

    let mut store = open_store(&root);
    assert!(store.catalog().relation_by_oid(target).is_err());
    assert!(store.catalog().index_by_oid(index_oid).is_err());
    assert!(store.catalog().constraint_by_oid(constraint_oid).is_err());
    assert_eq!(store.catalog().aux_rows(PG_ATTRDEF_RELATION).count(), 0);
    store.check_indexes().expect("index check");
    store.close().expect("close");
}

#[test]
fn shared_role_drop_persists() {
    let root = TempRoot::new("shared_role");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "shared_role_target");
    let role_oid = Oid::new(70_200);
    store
        .add_role(RoleEntry::new(role_oid, "droppable_role").unwrap())
        .expect("add role");
    let database = store
        .create_database("droppable_db", BOOTSTRAP_SUPERUSER)
        .expect("create database");
    store
        .add_dependency(Dependency::new(
            ObjectAddress::new(PG_AUTHID_RELATION, role_oid),
            address(target),
            DependencyKind::Normal,
        ))
        .expect("role dependency");
    store
        .add_dependency(Dependency::new(
            ObjectAddress::new(PG_DATABASE_RELATION, database),
            address(target),
            DependencyKind::Normal,
        ))
        .expect("database dependency");

    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    store.apply_drop(&plan).expect("apply");
    assert!(store.catalog().role_by_oid(role_oid).is_err());
    assert!(store.catalog().database("droppable_db").is_err());
    store.close().expect("close");

    let store = open_store(&root);
    assert!(store.catalog().role_by_oid(role_oid).is_err());
    assert!(store.catalog().database("droppable_db").is_err());
    store.close().expect("close");
}

// ---------------------------------------------------------------------------
// Crash
// ---------------------------------------------------------------------------

#[test]
fn crash_child_applies_drop_then_aborts() {
    let Ok(root) = std::env::var("RUSTY_CATALOG_CRASH_DROP_ROOT") else {
        return;
    };
    if std::env::var("RUSTY_CATALOG_CRASH_DROP_CHILD").is_err() {
        return;
    }
    let mut store = CatalogStore::open(Path::new(&root)).expect("child open");
    let target = store
        .catalog()
        .relation("crash_drop_target")
        .expect("target")
        .oid;
    let plan = store
        .plan_drop(address(target), DropBehavior::Cascade)
        .expect("plan");
    let mut transaction = store.transaction().expect("begin");
    transaction.apply_drop(&plan).expect("stage drop");
    std::process::abort();
}

#[test]
fn crash_mid_drop_is_atomic() {
    let root = TempRoot::new("crash_atomic");
    let mut store = create_store(&root);
    let target = create_relation(&mut store, "crash_drop_target");
    let child = create_relation(&mut store, "crash_drop_child");
    depend(&mut store, child, target);
    store.close().expect("close");

    let executable = std::env::current_exe().expect("test executable");
    let status = std::process::Command::new(executable)
        .arg("--exact")
        .arg("crash_child_applies_drop_then_aborts")
        .arg("--nocapture")
        .env("RUSTY_CATALOG_CRASH_DROP_ROOT", root.path())
        .env("RUSTY_CATALOG_CRASH_DROP_CHILD", "1")
        .status()
        .expect("spawn child");
    assert!(!status.success(), "child must abort");

    let mut store = open_store(&root);
    assert!(store.catalog().relation_by_oid(target).is_ok());
    assert!(store.catalog().relation_by_oid(child).is_ok());
    assert!(
        !store
            .lookup_by_index("pg_class_oid_index", &[oid_datum(target)])
            .expect("lookup")
            .is_empty()
    );
    store.check_indexes().expect("index check");
    store.close().expect("close");
}
