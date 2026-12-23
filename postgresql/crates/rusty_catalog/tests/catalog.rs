//! Integration tests for the in-memory catalog and bootstrap definitions.

use std::error::Error;

use rusty_catalog::{
    Attribute, BOOTSTRAP_SUPERUSER, Catalog, CatalogError, ConstraintEntry, ConstraintKind,
    Dependency, DependencyKind, FIRST_NORMAL_OBJECT_ID, FunctionEntry, Ident, IndexEntry,
    MAX_IDENTIFIER_BYTES, Namespace, ObjectAddress, Oid, OidAllocator, PG_AM_RELATION,
    PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION,
    PG_CONSTRAINT_RELATION, PG_DATABASE_OWNER_ROLE, PG_DATABASE_RELATION, PG_DEPEND_RELATION,
    PG_INDEX_RELATION, PG_NAMESPACE_RELATION, PG_PROC_RELATION, PG_TOAST_NAMESPACE,
    PG_TYPE_RELATION, POSTGRES_DATABASE, PUBLIC_NAMESPACE, Privilege, RelKind, Relation, RoleEntry,
    TEMPLATE1_DATABASE, TypeCategory, TypeEntry,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn bootstrapped() -> Catalog {
    Catalog::bootstrap().expect("bootstrap catalog")
}

fn add_relation(catalog: &mut Catalog, namespace: Oid, name: &str) -> Oid {
    let oid = catalog.allocate_oid().expect("allocate relation oid");
    let relation = Relation::new(oid, name, namespace, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .expect("valid relation");
    catalog.add_relation(relation).expect("add relation");
    oid
}

// ---------------------------------------------------------------------------
// OID allocation
// ---------------------------------------------------------------------------

#[test]
fn oid_allocation_is_monotonic() {
    let mut catalog = bootstrapped();
    let first = catalog.allocate_oid().expect("first oid");
    let second = catalog.allocate_oid().expect("second oid");
    assert!(first >= FIRST_NORMAL_OBJECT_ID);
    assert!(second > first);
}

#[test]
fn oid_allocator_wraparound_reports_out_of_oids() {
    let mut allocator = OidAllocator::with_start(Oid::new(u32::MAX - 1));
    assert_eq!(allocator.allocate(), Ok(Oid::new(u32::MAX - 1)));
    assert_eq!(allocator.allocate(), Ok(Oid::new(u32::MAX)));
    assert!(allocator.is_exhausted());
    assert_eq!(allocator.allocate(), Err(CatalogError::OutOfOids));
}

#[test]
fn oid_allocator_reserve_skips_fixed_oids() {
    let mut allocator = OidAllocator::with_start(Oid::new(100));
    assert!(allocator.reserve(Oid::new(102)));
    assert_eq!(allocator.next_oid(), Oid::new(103));
    assert!(!allocator.reserve(Oid::new(50)));
    assert_eq!(allocator.next_oid(), Oid::new(103));
}

#[test]
fn bootstrap_oid_allocator_starts_at_first_normal_object_id() {
    let catalog = bootstrapped();
    assert_eq!(catalog.oid_allocator().next_oid(), FIRST_NORMAL_OBJECT_ID);
    assert!(!catalog.contains_oid(FIRST_NORMAL_OBJECT_ID));
}

#[test]
fn bootstrap_objects_use_oids_below_the_normal_range() {
    let catalog = bootstrapped();
    assert!(
        catalog
            .relations()
            .all(|relation| relation.oid < FIRST_NORMAL_OBJECT_ID)
    );
    assert!(
        catalog
            .types()
            .all(|entry| entry.oid < FIRST_NORMAL_OBJECT_ID)
    );
}

// ---------------------------------------------------------------------------
// Identifier rules
// ---------------------------------------------------------------------------

#[test]
fn unquoted_identifier_is_folded_to_lower_case() {
    assert_eq!(Ident::unquoted("MixedCase").unwrap().as_str(), "mixedcase");
}

#[test]
fn quoted_identifier_preserves_case_and_unescapes_quotes() {
    assert_eq!(Ident::quoted("MixedCase").unwrap().as_str(), "MixedCase");
    assert_eq!(Ident::parse("\"MixedCase\"").unwrap().as_str(), "MixedCase");
    assert_eq!(Ident::parse("\"a\"\"b\"").unwrap().as_str(), "a\"b");
}

#[test]
fn identifier_is_truncated_to_63_bytes() {
    assert_eq!(MAX_IDENTIFIER_BYTES, 63);
    let long = "a".repeat(70);
    let ident = Ident::unquoted(&long).unwrap();
    assert_eq!(ident.as_str().len(), 63);
}

#[test]
fn multibyte_identifier_truncation_stays_on_a_character_boundary() {
    let long = "é".repeat(40); // 80 bytes
    let ident = Ident::unquoted(&long).unwrap();
    assert_eq!(ident.as_str().len(), 62);
    assert_eq!(ident.as_str().chars().count(), 31);
}

#[test]
fn identifier_rejects_empty_and_nul() {
    assert!(matches!(
        Ident::unquoted(""),
        Err(CatalogError::InvalidName(_))
    ));
    assert!(matches!(
        Ident::unquoted("bad\0name"),
        Err(CatalogError::InvalidName(_))
    ));
    assert!(matches!(
        Ident::parse("\"unterminated"),
        Err(CatalogError::InvalidName(_))
    ));
}

// ---------------------------------------------------------------------------
// Lookup and search_path
// ---------------------------------------------------------------------------

#[test]
fn namespace_lookup_folds_case() {
    let catalog = bootstrapped();
    assert_eq!(
        catalog.namespace("PG_CATALOG").unwrap().oid,
        PG_CATALOG_NAMESPACE
    );
    assert_eq!(
        catalog.namespace("\"pg_catalog\"").unwrap().oid,
        PG_CATALOG_NAMESPACE
    );
}

#[test]
fn search_path_picks_the_first_matching_relation() {
    let mut catalog = bootstrapped();
    let app1 = catalog
        .create_namespace("app1", BOOTSTRAP_SUPERUSER)
        .expect("app1");
    let app2 = catalog
        .create_namespace("app2", BOOTSTRAP_SUPERUSER)
        .expect("app2");
    add_relation(&mut catalog, app1, "items");
    add_relation(&mut catalog, app2, "items");

    catalog.set_search_path(&["app1", "app2"]).unwrap();
    assert_eq!(catalog.relation("items").unwrap().namespace, app1);

    catalog.set_search_path(&["app2", "app1"]).unwrap();
    assert_eq!(catalog.relation("items").unwrap().namespace, app2);
}

#[test]
fn pg_catalog_is_searched_before_user_schemas() {
    let mut catalog = bootstrapped();
    let shadow = add_relation(&mut catalog, PUBLIC_NAMESPACE, "pg_class");
    assert_eq!(catalog.relation("pg_class").unwrap().oid, PG_CLASS_RELATION);
    assert_eq!(
        catalog
            .relation_in(PUBLIC_NAMESPACE, "pg_class")
            .unwrap()
            .oid,
        shadow
    );
}

#[test]
fn relation_lookup_reports_missing_name() {
    let catalog = bootstrapped();
    let error = catalog.relation("does_not_exist").unwrap_err();
    assert!(matches!(error, CatalogError::NotFound(_)));
    assert!(error.to_string().contains("does_not_exist"));
}

#[test]
fn search_path_entries_are_folded_and_resettable() {
    let mut catalog = bootstrapped();
    catalog.set_search_path(&["PG_CATALOG", "Public"]).unwrap();
    assert_eq!(
        catalog.search_path(),
        &["pg_catalog".to_owned(), "public".to_owned()]
    );
    catalog.reset_search_path();
    assert_eq!(
        catalog.search_path(),
        &["pg_catalog".to_owned(), "public".to_owned()]
    );
}

#[test]
fn type_lookup_respects_search_path() {
    let mut catalog = bootstrapped();
    let app = catalog
        .create_namespace("app", BOOTSTRAP_SUPERUSER)
        .expect("app");
    let oid = catalog.allocate_oid().unwrap();
    catalog
        .add_type(TypeEntry::new(oid, "custom", app, 4, true, TypeCategory::User).unwrap())
        .unwrap();

    assert!(matches!(
        catalog.type_entry("custom"),
        Err(CatalogError::NotFound(_))
    ));
    catalog.set_search_path(&["app"]).unwrap();
    assert_eq!(catalog.type_entry("CUSTOM").unwrap().oid, oid);
}

// ---------------------------------------------------------------------------
// Duplicate detection
// ---------------------------------------------------------------------------

#[test]
fn duplicate_namespace_name_is_rejected() {
    let mut catalog = bootstrapped();
    let duplicate = Namespace::new(Oid::new(9000), "public", BOOTSTRAP_SUPERUSER).unwrap();
    assert!(matches!(
        catalog.add_namespace(duplicate),
        Err(CatalogError::Duplicate(_))
    ));
}

#[test]
fn duplicate_namespace_oid_is_rejected() {
    let mut catalog = bootstrapped();
    let duplicate = Namespace::new(PG_CATALOG_NAMESPACE, "other", BOOTSTRAP_SUPERUSER).unwrap();
    assert!(matches!(
        catalog.add_namespace(duplicate),
        Err(CatalogError::Duplicate(_))
    ));
}

#[test]
fn duplicate_relation_name_in_same_namespace_is_rejected() {
    let mut catalog = bootstrapped();
    add_relation(&mut catalog, PUBLIC_NAMESPACE, "dup");
    let oid = catalog.allocate_oid().unwrap();
    let duplicate = Relation::new(
        oid,
        "dup",
        PUBLIC_NAMESPACE,
        RelKind::Table,
        BOOTSTRAP_SUPERUSER,
    )
    .unwrap();
    assert!(matches!(
        catalog.add_relation(duplicate),
        Err(CatalogError::Duplicate(_))
    ));
}

#[test]
fn same_relation_name_in_different_namespaces_is_allowed() {
    let mut catalog = bootstrapped();
    let app = catalog
        .create_namespace("app", BOOTSTRAP_SUPERUSER)
        .expect("app");
    let public_oid = add_relation(&mut catalog, PUBLIC_NAMESPACE, "shared_name");
    let app_oid = add_relation(&mut catalog, app, "shared_name");
    assert_ne!(public_oid, app_oid);
    assert_eq!(
        catalog
            .relation_in(PUBLIC_NAMESPACE, "shared_name")
            .unwrap()
            .oid,
        public_oid
    );
    assert_eq!(
        catalog.relation_in(app, "shared_name").unwrap().oid,
        app_oid
    );
}

// ---------------------------------------------------------------------------
// Dependencies
// ---------------------------------------------------------------------------

#[test]
fn dependency_recording_and_lookup() {
    let mut catalog = bootstrapped();
    let dependent = ObjectAddress::new(PG_CLASS_RELATION, PG_CLASS_RELATION);
    let referenced = ObjectAddress::new(PG_NAMESPACE_RELATION, PG_CATALOG_NAMESPACE);

    assert!(catalog.has_dependency(dependent, referenced));
    assert!(
        catalog
            .dependencies_of(dependent)
            .any(|dependency| dependency.referenced == referenced)
    );
    assert!(
        catalog
            .dependents_of(referenced)
            .any(|dependency| dependency.dependent == dependent)
    );
    assert!(catalog.dependency_count() > 0);

    let duplicate = Dependency::new(dependent, referenced, DependencyKind::Normal);
    assert!(matches!(
        catalog.add_dependency(duplicate),
        Err(CatalogError::Duplicate(_))
    ));
}

// ---------------------------------------------------------------------------
// Bootstrap contents
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_populates_core_namespaces() {
    let catalog = bootstrapped();
    assert_eq!(
        catalog.namespace("pg_catalog").unwrap().oid,
        PG_CATALOG_NAMESPACE
    );
    assert_eq!(
        catalog.namespace("pg_toast").unwrap().oid,
        PG_TOAST_NAMESPACE
    );
    assert_eq!(catalog.namespace("public").unwrap().oid, PUBLIC_NAMESPACE);
    assert_eq!(
        catalog.namespace("information_schema").unwrap().oid,
        rusty_catalog::INFORMATION_SCHEMA_NAMESPACE
    );
    assert_eq!(catalog.namespaces().count(), 4);
}

#[test]
fn bootstrap_populates_core_relations() {
    let catalog = bootstrapped();
    let core = [
        PG_TYPE_RELATION,
        PG_ATTRIBUTE_RELATION,
        PG_PROC_RELATION,
        PG_CLASS_RELATION,
        PG_AUTHID_RELATION,
        PG_DATABASE_RELATION,
        PG_AM_RELATION,
        PG_CONSTRAINT_RELATION,
        PG_DEPEND_RELATION,
        PG_INDEX_RELATION,
        PG_NAMESPACE_RELATION,
    ];
    for oid in core {
        let relation = catalog.relation_by_oid(oid).unwrap();
        assert_eq!(relation.namespace, PG_CATALOG_NAMESPACE);
        assert_eq!(relation.relkind, RelKind::Table);
        assert!(relation.columns.len() > 1);
        assert!(relation.is_system());
    }
    assert_eq!(
        catalog.relations_in(PG_CATALOG_NAMESPACE).count(),
        rusty_catalog::SYSTEM_RELATIONS.len()
    );
}

#[test]
fn bootstrap_populates_core_types_and_arrays() {
    let catalog = bootstrapped();
    let int4 = catalog.type_by_oid(Oid::new(23)).unwrap();
    assert_eq!(int4.name, "int4");
    assert_eq!(int4.array_oid, Oid::new(1007));
    let int4_array = catalog.type_by_oid(Oid::new(1007)).unwrap();
    assert_eq!(int4_array.name, "_int4");
    assert_eq!(int4_array.element_oid, Oid::new(23));
    assert!(int4_array.is_array());
    assert_eq!(catalog.type_entry("INT4").unwrap().oid, Oid::new(23));
    assert_eq!(catalog.type_entry("text").unwrap().name, "text");
}

#[test]
fn bootstrap_populates_databases_and_roles() {
    let catalog = bootstrapped();
    assert_eq!(
        catalog.database("template1").unwrap().oid,
        TEMPLATE1_DATABASE
    );
    assert_eq!(catalog.database("TEMPLATE1").unwrap().name, "template1");
    let template0 = catalog.database("template0").unwrap();
    assert!(template0.is_template);
    assert!(!template0.allow_connections);
    assert_eq!(catalog.database("postgres").unwrap().oid, POSTGRES_DATABASE);

    let bootstrap_role = catalog.role("postgres").unwrap();
    assert_eq!(bootstrap_role.oid, BOOTSTRAP_SUPERUSER);
    assert!(bootstrap_role.superuser);
    assert!(bootstrap_role.login);

    // The predefined roles PostgreSQL ships, plus `pg_database_owner`.
    let monitor = catalog.role("pg_monitor").unwrap();
    assert_eq!(monitor.oid, Oid::new(3373));
    assert!(!monitor.superuser);
    assert!(monitor.inherit);
    assert!(!monitor.login);
    assert_eq!(
        catalog.role("pg_database_owner").unwrap().oid,
        PG_DATABASE_OWNER_ROLE
    );
    assert_eq!(catalog.roles().count(), 17);
    assert_eq!(catalog.auth_members().count(), 3);
}

// ---------------------------------------------------------------------------
// Attributes
// ---------------------------------------------------------------------------

#[test]
fn dropped_attribute_is_hidden_from_name_lookup() {
    let mut catalog = bootstrapped();
    let relation = add_relation(&mut catalog, PUBLIC_NAMESPACE, "t");
    catalog
        .add_attribute(relation, Attribute::new("a", Oid::new(23), 1).unwrap())
        .unwrap();

    assert_eq!(catalog.attribute(relation, "A").unwrap().name, "a");
    catalog.drop_attribute(relation, 1).unwrap();

    assert!(matches!(
        catalog.attribute(relation, "a"),
        Err(CatalogError::NotFound(_))
    ));
    assert!(catalog.attribute_by_number(relation, 1).unwrap().dropped);
    assert_eq!(
        catalog
            .relation_by_oid(relation)
            .unwrap()
            .visible_attributes()
            .count(),
        0
    );
}

#[test]
fn duplicate_attribute_number_is_rejected() {
    let mut catalog = bootstrapped();
    let relation = add_relation(&mut catalog, PUBLIC_NAMESPACE, "t");
    catalog
        .add_attribute(relation, Attribute::new("a", Oid::new(23), 1).unwrap())
        .unwrap();
    assert!(matches!(
        catalog.add_attribute(relation, Attribute::new("b", Oid::new(25), 1).unwrap()),
        Err(CatalogError::Duplicate(_))
    ));
}

#[test]
fn duplicate_live_attribute_name_is_rejected_but_dropped_names_can_be_reused() {
    let mut catalog = bootstrapped();
    let relation = add_relation(&mut catalog, PUBLIC_NAMESPACE, "t");
    catalog
        .add_attribute(relation, Attribute::new("a", Oid::new(23), 1).unwrap())
        .unwrap();
    assert!(matches!(
        catalog.add_attribute(relation, Attribute::new("a", Oid::new(25), 2).unwrap()),
        Err(CatalogError::Duplicate(_))
    ));

    catalog.drop_attribute(relation, 1).unwrap();
    catalog
        .add_attribute(relation, Attribute::new("a", Oid::new(25), 2).unwrap())
        .unwrap();
    assert_eq!(catalog.attribute(relation, "a").unwrap().attnum, 2);
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

#[test]
fn permission_owner_is_allowed() {
    let catalog = bootstrapped();
    assert!(
        catalog
            .check_access(BOOTSTRAP_SUPERUSER, BOOTSTRAP_SUPERUSER, Privilege::Create)
            .is_ok()
    );
}

#[test]
fn permission_non_owner_is_denied() {
    let mut catalog = bootstrapped();
    let alice = Oid::new(20_000);
    catalog
        .add_role(RoleEntry::new(alice, "alice").unwrap())
        .unwrap();
    let error = catalog
        .check_access(BOOTSTRAP_SUPERUSER, alice, Privilege::Select)
        .unwrap_err();
    assert!(matches!(error, CatalogError::PermissionDenied(_)));
    assert!(error.to_string().contains("SELECT"));
}

#[test]
fn permission_superuser_bypasses_ownership() {
    let mut catalog = bootstrapped();
    let root = Oid::new(20_001);
    catalog
        .add_role(RoleEntry::new(root, "root").unwrap().with_superuser(true))
        .unwrap();
    assert!(
        catalog
            .check_access(PUBLIC_NAMESPACE, root, Privilege::Usage)
            .is_ok()
    );
}

// ---------------------------------------------------------------------------
// Creation helpers and misc entries
// ---------------------------------------------------------------------------

#[test]
fn create_namespace_allocates_a_normal_oid() {
    let mut catalog = bootstrapped();
    let oid = catalog
        .create_namespace("App", BOOTSTRAP_SUPERUSER)
        .expect("create namespace");
    assert!(oid >= FIRST_NORMAL_OBJECT_ID);
    assert_eq!(catalog.namespace("app").unwrap().oid, oid);
    assert_eq!(catalog.namespace("APP").unwrap().oid, oid);
    assert_eq!(catalog.namespace("\"app\"").unwrap().oid, oid);
    assert!(catalog.namespace("\"App\"").is_err());
}

#[test]
fn create_namespace_requires_a_known_owner() {
    let mut catalog = bootstrapped();
    assert!(matches!(
        catalog.create_namespace("x", Oid::new(999_999)),
        Err(CatalogError::NotFound(_))
    ));
}

#[test]
fn create_relation_allocates_and_registers() {
    let mut catalog = bootstrapped();
    let oid = catalog
        .create_relation(
            PUBLIC_NAMESPACE,
            "Users",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create relation");
    assert!(oid >= FIRST_NORMAL_OBJECT_ID);
    assert_eq!(catalog.relation("users").unwrap().oid, oid);
    assert_eq!(
        catalog.relation_by_oid(oid).unwrap().relkind,
        RelKind::Table
    );
}

#[test]
fn function_overloads_are_resolved_by_argument_types() {
    let mut catalog = bootstrapped();
    let int4 = Oid::new(23);
    let text = Oid::new(25);
    let f_int = catalog.allocate_oid().unwrap();
    catalog
        .add_function(
            FunctionEntry::new(
                f_int,
                "f",
                PG_CATALOG_NAMESPACE,
                BOOTSTRAP_SUPERUSER,
                vec![int4],
                int4,
                "f_int",
            )
            .unwrap(),
        )
        .unwrap();
    let f_text = catalog.allocate_oid().unwrap();
    catalog
        .add_function(
            FunctionEntry::new(
                f_text,
                "f",
                PG_CATALOG_NAMESPACE,
                BOOTSTRAP_SUPERUSER,
                vec![text],
                text,
                "f_text",
            )
            .unwrap(),
        )
        .unwrap();

    assert_eq!(catalog.find_function("f", &[int4]).unwrap().oid, f_int);
    assert_eq!(catalog.find_function("F", &[text]).unwrap().oid, f_text);
    assert!(matches!(
        catalog.find_function("f", &[Oid::new(21)]),
        Err(CatalogError::NotFound(_))
    ));

    let duplicate_oid = catalog.allocate_oid().unwrap();
    let duplicate = FunctionEntry::new(
        duplicate_oid,
        "f",
        PG_CATALOG_NAMESPACE,
        BOOTSTRAP_SUPERUSER,
        vec![int4],
        int4,
        "duplicate",
    )
    .unwrap();
    assert!(matches!(
        catalog.add_function(duplicate),
        Err(CatalogError::Duplicate(_))
    ));
}

#[test]
fn constraint_and_index_registration() {
    let mut catalog = bootstrapped();
    let relation = add_relation(&mut catalog, PUBLIC_NAMESPACE, "orders");

    let constraint_oid = catalog.allocate_oid().unwrap();
    let constraint = ConstraintEntry::new(
        constraint_oid,
        "orders_pkey",
        PG_CATALOG_NAMESPACE,
        relation,
        ConstraintKind::PrimaryKey,
    )
    .unwrap()
    .with_columns(vec![1]);
    catalog.add_constraint(constraint).unwrap();
    assert_eq!(
        catalog.constraint_by_oid(constraint_oid).unwrap().columns,
        vec![1]
    );
    assert_eq!(catalog.constraints_on(relation).count(), 1);

    let index_oid = catalog.allocate_oid().unwrap();
    let index = IndexEntry::new(
        index_oid,
        "orders_pkey_idx",
        PG_CATALOG_NAMESPACE,
        relation,
        Oid::new(403),
    )
    .unwrap()
    .with_unique(true)
    .with_primary(true)
    .with_columns(vec![1]);
    catalog.add_index(index).unwrap();
    assert!(catalog.index_by_oid(index_oid).unwrap().unique);
    assert_eq!(catalog.indexes_on(relation).count(), 1);
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[test]
fn catalog_error_display_is_descriptive() {
    let cases = [
        (CatalogError::NotFound("relation \"x\"".into()), "not found"),
        (
            CatalogError::Duplicate("namespace \"public\"".into()),
            "already exists",
        ),
        (CatalogError::InvalidName("empty".into()), "invalid"),
        (
            CatalogError::PermissionDenied("SELECT".into()),
            "permission denied",
        ),
        (CatalogError::OutOfOids, "OID"),
    ];
    for (error, needle) in cases {
        assert!(error.to_string().contains(needle), "{error}");
    }

    let boxed: Box<dyn Error> = Box::new(CatalogError::OutOfOids);
    assert_eq!(boxed.to_string(), "OID count exceeded");
}
