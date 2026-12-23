//! Tests for dependency resolution and drop planning.

use rusty_catalog::{
    BOOTSTRAP_SUPERUSER, Catalog, CatalogError, Dependency, DependencyKind, DropBehavior, DropPlan,
    ObjectAddress, Oid, PG_AM_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION,
    PG_CLASS_RELATION, PG_DATABASE_RELATION, PG_EXTENSION_RELATION, PUBLIC_NAMESPACE, RelKind,
    RoleEntry, plan_drop,
};

fn catalog() -> Catalog {
    Catalog::bootstrap().expect("bootstrap catalog")
}

fn relation(catalog: &mut Catalog, name: &str) -> ObjectAddress {
    let oid = catalog
        .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .expect("create relation");
    ObjectAddress::new(PG_CLASS_RELATION, oid)
}

fn depend(
    catalog: &mut Catalog,
    dependent: ObjectAddress,
    referenced: ObjectAddress,
    kind: DependencyKind,
) {
    catalog
        .add_dependency(Dependency::new(dependent, referenced, kind))
        .expect("add dependency");
}

fn position(plan: &DropPlan, address: ObjectAddress) -> usize {
    plan.order
        .iter()
        .position(|entry| *entry == address)
        .unwrap_or_else(|| panic!("{address} missing from {:?}", plan.order))
}

// ---------------------------------------------------------------------------
// Direct and transitive edges
// ---------------------------------------------------------------------------

#[test]
fn direct_dependents_and_dependencies() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "a");
    let b = relation(&mut catalog, "b");
    depend(&mut catalog, b, a, DependencyKind::Normal);

    assert_eq!(catalog.direct_dependents(a), vec![b]);
    assert_eq!(catalog.direct_dependencies(b), vec![a]);
    assert!(catalog.dependents(a.object).contains(&b));
    assert!(catalog.dependencies(b.object).contains(&a));
}

#[test]
fn oid_based_edges_ignore_the_catalog_class() {
    let mut catalog = catalog();
    let oid = Oid::new(60_000);
    let as_relation = ObjectAddress::new(PG_CLASS_RELATION, oid);
    let as_type = ObjectAddress::new(PG_ATTRIBUTE_RELATION, oid);
    depend(&mut catalog, as_relation, as_type, DependencyKind::Normal);
    assert_eq!(catalog.dependents(oid), vec![as_relation]);
    assert_eq!(catalog.dependencies(oid), vec![as_type]);
}

#[test]
fn dependent_closure_is_transitive() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "closure_a");
    let b = relation(&mut catalog, "closure_b");
    let c = relation(&mut catalog, "closure_c");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    depend(&mut catalog, c, b, DependencyKind::Normal);

    let closure = catalog.dependent_closure(a.object);
    assert!(closure.contains(&b));
    assert!(closure.contains(&c));
}

#[test]
fn dependent_closure_terminates_on_cycles() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "cycle_a");
    let b = relation(&mut catalog, "cycle_b");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    depend(&mut catalog, a, b, DependencyKind::Normal);

    let closure = catalog.dependent_closure(a.object);
    assert!(closure.contains(&b));
    assert!(closure.len() <= 2);
}

// ---------------------------------------------------------------------------
// RESTRICT
// ---------------------------------------------------------------------------

#[test]
fn restrict_lists_the_direct_dependents() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "restrict_a");
    let b = relation(&mut catalog, "restrict_b");
    let c = relation(&mut catalog, "restrict_c");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    depend(&mut catalog, c, a, DependencyKind::Normal);

    let error = plan_drop(&catalog, a, DropBehavior::Restrict).unwrap_err();
    match error {
        CatalogError::Blocked { object, dependents } => {
            assert_eq!(object, a);
            assert_eq!(dependents, vec![b, c]);
        }
        other => panic!("expected Blocked, got {other}"),
    }
}

#[test]
fn restrict_allows_internal_dependencies() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "internal_a");
    let b = relation(&mut catalog, "internal_b");
    depend(&mut catalog, b, a, DependencyKind::Internal);

    let plan = plan_drop(&catalog, a, DropBehavior::Restrict).expect("restrict plan");
    assert_eq!(plan.order, vec![a]);
}

// ---------------------------------------------------------------------------
// CASCADE
// ---------------------------------------------------------------------------

#[test]
fn cascade_orders_dependents_before_dependencies() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "order_a");
    let b = relation(&mut catalog, "order_b");
    let c = relation(&mut catalog, "order_c");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    depend(&mut catalog, c, b, DependencyKind::Normal);

    let plan = plan_drop(&catalog, a, DropBehavior::Cascade).expect("cascade plan");
    assert_eq!(plan.order.len(), 3);
    assert!(position(&plan, c) < position(&plan, b));
    assert!(position(&plan, b) < position(&plan, a));
    assert_eq!(*plan.order.last().unwrap(), a);
    assert!(plan.blocked.is_empty());
}

#[test]
fn cascade_includes_multiple_branches() {
    let mut catalog = catalog();
    let root = relation(&mut catalog, "branch_root");
    let left = relation(&mut catalog, "branch_left");
    let right = relation(&mut catalog, "branch_right");
    depend(&mut catalog, left, root, DependencyKind::Normal);
    depend(&mut catalog, right, root, DependencyKind::Auto);

    let plan = plan_drop(&catalog, root, DropBehavior::Cascade).expect("cascade plan");
    assert_eq!(plan.order.len(), 3);
    assert!(plan.contains(left));
    assert!(plan.contains(right));
    assert!(plan.contains(root));
}

#[test]
fn cascade_reports_a_cycle() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "cycle_plan_a");
    let b = relation(&mut catalog, "cycle_plan_b");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    depend(&mut catalog, a, b, DependencyKind::Normal);

    let error = plan_drop(&catalog, a, DropBehavior::Cascade).unwrap_err();
    assert!(matches!(error, CatalogError::DependencyCycle(_)), "{error}");
}

// ---------------------------------------------------------------------------
// Extensions
// ---------------------------------------------------------------------------

#[test]
fn extension_members_are_not_expanded() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "ext_a");
    let member = relation(&mut catalog, "ext_member");
    let after = relation(&mut catalog, "ext_after");
    let extension = ObjectAddress::new(PG_EXTENSION_RELATION, Oid::new(60_100));
    depend(&mut catalog, member, a, DependencyKind::Normal);
    depend(&mut catalog, member, extension, DependencyKind::Extension);
    depend(&mut catalog, after, member, DependencyKind::Normal);

    let closure = catalog.dependent_closure(a.object);
    assert!(closure.contains(&member));
    assert!(!closure.contains(&after));

    let plan = plan_drop(&catalog, a, DropBehavior::Cascade).expect("cascade plan");
    assert!(!plan.contains(member));
    assert_eq!(plan.blocked_by(member), Some([extension].as_slice()));
}

#[test]
fn dropping_the_extension_includes_its_members() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "owned_a");
    let member = relation(&mut catalog, "owned_member");
    let after = relation(&mut catalog, "owned_after");
    let extension = ObjectAddress::new(PG_EXTENSION_RELATION, Oid::new(60_101));
    depend(&mut catalog, member, a, DependencyKind::Normal);
    depend(&mut catalog, member, extension, DependencyKind::Extension);
    depend(&mut catalog, after, member, DependencyKind::Normal);

    let plan = plan_drop(&catalog, extension, DropBehavior::Cascade).expect("cascade plan");
    assert!(plan.contains(member));
    assert!(plan.contains(after));
    assert!(plan.blocked.is_empty());

    let restrict = plan_drop(&catalog, extension, DropBehavior::Restrict).expect("restrict plan");
    assert_eq!(restrict.order, vec![extension]);
}

#[test]
fn auto_extension_kind_roundtrips() {
    assert_eq!(DependencyKind::AutoExtension.code(), 'x');
    assert_eq!(
        DependencyKind::from_code('x'),
        Some(DependencyKind::AutoExtension)
    );
}

// ---------------------------------------------------------------------------
// Shared objects
// ---------------------------------------------------------------------------

#[test]
fn shared_objects_are_dropped_with_their_dependents() {
    let mut catalog = catalog();
    let target = relation(&mut catalog, "shared_target");
    let role_oid = Oid::new(60_200);
    catalog
        .add_role(RoleEntry::new(role_oid, "shared_role").unwrap())
        .expect("add role");
    let database = catalog
        .create_database("shared_db", BOOTSTRAP_SUPERUSER)
        .expect("create database");
    let role = ObjectAddress::new(PG_AUTHID_RELATION, role_oid);
    let database_address = ObjectAddress::new(PG_DATABASE_RELATION, database);
    assert!(role.is_shared());
    assert!(database_address.is_shared());
    depend(&mut catalog, role, target, DependencyKind::Normal);
    depend(
        &mut catalog,
        database_address,
        target,
        DependencyKind::Normal,
    );

    let plan = plan_drop(&catalog, target, DropBehavior::Cascade).expect("cascade plan");
    assert!(plan.contains(role));
    assert!(plan.contains(database_address));
    catalog.apply_drop(&plan).expect("apply drop");
    assert!(catalog.role_by_oid(role_oid).is_err());
    assert!(catalog.database("shared_db").is_err());
    assert!(catalog.relation_by_oid(target.object).is_err());
}

// ---------------------------------------------------------------------------
// Applying plans
// ---------------------------------------------------------------------------

#[test]
fn dry_run_does_not_change_the_catalog() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "dry_a");
    let b = relation(&mut catalog, "dry_b");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    let plan = plan_drop(&catalog, a, DropBehavior::Cascade).expect("cascade plan");

    let report = catalog.apply_drop_dry_run(&plan).expect("dry run");
    assert_eq!(report.dropped.len(), 2);
    assert!(catalog.relation_by_oid(a.object).is_ok());
    assert!(catalog.relation_by_oid(b.object).is_ok());

    catalog.apply_drop(&plan).expect("apply");
    assert!(catalog.relation_by_oid(a.object).is_err());
    assert!(catalog.relation_by_oid(b.object).is_err());
}

#[test]
fn apply_drop_removes_dependency_rows() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "rows_a");
    let b = relation(&mut catalog, "rows_b");
    depend(&mut catalog, b, a, DependencyKind::Normal);
    let before = catalog.dependency_rows().count();
    let plan = plan_drop(&catalog, a, DropBehavior::Cascade).expect("cascade plan");
    catalog.apply_drop(&plan).expect("apply");
    assert_eq!(catalog.dependency_rows().count(), before - 1);
    assert!(catalog.dependents(a.object).is_empty());
}

#[test]
fn apply_drop_is_all_or_nothing() {
    let mut catalog = catalog();
    let a = relation(&mut catalog, "atomic_a");
    let plan = DropPlan {
        order: vec![a, ObjectAddress::new(PG_AM_RELATION, Oid::new(99_999))],
        blocked: Vec::new(),
    };
    let error = catalog.apply_drop(&plan).unwrap_err();
    assert!(matches!(error, CatalogError::InvalidOperation(_)));
    assert!(catalog.relation_by_oid(a.object).is_ok());
}

#[test]
fn attribute_drops_go_through_the_plan() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "plan_attribute");
    catalog
        .add_attribute(
            table.object,
            rusty_catalog::Attribute::new("id", Oid::new(23), 1).unwrap(),
        )
        .expect("add attribute");
    let attribute = ObjectAddress::with_sub_id(PG_ATTRIBUTE_RELATION, table.object, 1);
    let plan = DropPlan {
        order: vec![attribute],
        blocked: Vec::new(),
    };
    catalog.apply_drop(&plan).expect("apply");
    assert!(
        catalog
            .attribute_by_number(table.object, 1)
            .unwrap()
            .dropped
    );
}
