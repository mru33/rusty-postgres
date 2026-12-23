//! Tests for the catalog introspection helpers.

use rusty_catalog::{
    Attribute, AuxRow, BOOTSTRAP_SUPERUSER, Catalog, ConstraintEntry, ConstraintKind,
    ForeignKeyAction, FunctionEntry, IndexEntry, Oid, PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION,
    PG_CATALOG_NAMESPACE, PG_CLASS_RELATION, PG_DESCRIPTION_RELATION, PUBLIC_NAMESPACE, RelKind,
    oid_datum, quote_ident,
};
use rusty_types::Datum;

fn catalog() -> Catalog {
    Catalog::bootstrap().expect("bootstrap catalog")
}

fn relation(catalog: &mut Catalog, name: &str) -> Oid {
    catalog
        .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .expect("create relation")
}

fn add_column(catalog: &mut Catalog, relation: Oid, name: &str, type_oid: Oid, attnum: i16) {
    catalog
        .add_attribute(relation, Attribute::new(name, type_oid, attnum).unwrap())
        .expect("add attribute");
}

fn description(catalog: &mut Catalog, object: Oid, classoid: Oid, sub_id: i32, text: &str) {
    let row = AuxRow::new(
        PG_DESCRIPTION_RELATION,
        vec![
            oid_datum(object),
            oid_datum(classoid),
            Datum::Int4(sub_id),
            Datum::Text(text.into()),
        ],
    )
    .unwrap();
    catalog.add_aux_row(row).expect("add description");
}

// ---------------------------------------------------------------------------
// Qualified names
// ---------------------------------------------------------------------------

#[test]
fn qualified_name_quotes_when_needed() {
    let mut catalog = catalog();
    let plain = relation(&mut catalog, "simple");
    assert_eq!(
        catalog.relation_qualified_name(plain).as_deref(),
        Some("public.simple")
    );
    let mixed = catalog
        .create_relation(
            PUBLIC_NAMESPACE,
            "\"Order Items\"",
            RelKind::Table,
            BOOTSTRAP_SUPERUSER,
        )
        .expect("create quoted relation");
    assert_eq!(
        catalog.relation_qualified_name(mixed).as_deref(),
        Some("public.\"Order Items\"")
    );
}

#[test]
fn qualified_name_is_none_for_unknown_relation() {
    let catalog = catalog();
    assert_eq!(catalog.relation_qualified_name(Oid::new(99_999)), None);
}

// ---------------------------------------------------------------------------
// Index definitions
// ---------------------------------------------------------------------------

#[test]
fn indexdef_renders_a_simple_index() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "orders");
    add_column(&mut catalog, table, "id", Oid::new(23), 1);
    let index_oid = catalog.allocate_oid().expect("index oid");
    catalog
        .add_index(
            IndexEntry::new(
                index_oid,
                "orders_id_idx",
                PUBLIC_NAMESPACE,
                table,
                Oid::new(403),
            )
            .unwrap()
            .with_columns(vec![1]),
        )
        .expect("add index");
    assert_eq!(
        catalog.indexdef(index_oid).as_deref(),
        Some("CREATE INDEX orders_id_idx ON public.orders USING btree (id)")
    );
}

#[test]
fn indexdef_renders_a_unique_index() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "users");
    add_column(&mut catalog, table, "email", Oid::new(25), 1);
    let index_oid = catalog.allocate_oid().expect("index oid");
    catalog
        .add_index(
            IndexEntry::new(
                index_oid,
                "users_email_key",
                PUBLIC_NAMESPACE,
                table,
                Oid::new(403),
            )
            .unwrap()
            .with_unique(true)
            .with_columns(vec![1]),
        )
        .expect("add index");
    assert_eq!(
        catalog.indexdef(index_oid).as_deref(),
        Some("CREATE UNIQUE INDEX users_email_key ON public.users USING btree (email)")
    );
}

#[test]
fn indexdef_renders_expressions_and_predicates() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "users");
    add_column(&mut catalog, table, "id", Oid::new(23), 1);
    add_column(&mut catalog, table, "email", Oid::new(25), 2);
    let index_oid = catalog.allocate_oid().expect("index oid");
    catalog
        .add_index(
            IndexEntry::new(
                index_oid,
                "users_expr_idx",
                PUBLIC_NAMESPACE,
                table,
                Oid::new(403),
            )
            .unwrap()
            .with_columns(vec![0, 2])
            .with_expression("lower(email)")
            .with_predicate("email IS NOT NULL"),
        )
        .expect("add index");
    assert_eq!(
        catalog.indexdef(index_oid).as_deref(),
        Some(
            "CREATE INDEX users_expr_idx ON public.users USING btree (lower(email), email) WHERE email IS NOT NULL"
        )
    );
}

#[test]
fn indexdef_is_none_for_unknown_index() {
    let catalog = catalog();
    assert_eq!(catalog.indexdef(Oid::new(99_999)), None);
}

// ---------------------------------------------------------------------------
// Constraint definitions
// ---------------------------------------------------------------------------

#[test]
fn constraintdef_renders_check() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "checks");
    add_column(&mut catalog, table, "id", Oid::new(23), 1);
    let oid = catalog.allocate_oid().expect("constraint oid");
    catalog
        .add_constraint(
            ConstraintEntry::new(
                oid,
                "positive",
                PUBLIC_NAMESPACE,
                table,
                ConstraintKind::Check,
            )
            .unwrap()
            .with_expression("id > 0"),
        )
        .expect("add constraint");
    assert_eq!(
        catalog.constraintdef(oid).as_deref(),
        Some("CHECK (id > 0)")
    );
}

#[test]
fn constraintdef_renders_unique() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "uniques");
    add_column(&mut catalog, table, "id", Oid::new(23), 1);
    add_column(&mut catalog, table, "email", Oid::new(25), 2);
    let oid = catalog.allocate_oid().expect("constraint oid");
    catalog
        .add_constraint(
            ConstraintEntry::new(oid, "pair", PUBLIC_NAMESPACE, table, ConstraintKind::Unique)
                .unwrap()
                .with_columns(vec![1, 2]),
        )
        .expect("add constraint");
    assert_eq!(
        catalog.constraintdef(oid).as_deref(),
        Some("UNIQUE (id, email)")
    );
}

#[test]
fn constraintdef_renders_primary_key() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "keys");
    add_column(&mut catalog, table, "id", Oid::new(23), 1);
    let oid = catalog.allocate_oid().expect("constraint oid");
    catalog
        .add_constraint(
            ConstraintEntry::new(
                oid,
                "keys_pkey",
                PUBLIC_NAMESPACE,
                table,
                ConstraintKind::PrimaryKey,
            )
            .unwrap()
            .with_columns(vec![1]),
        )
        .expect("add constraint");
    assert_eq!(
        catalog.constraintdef(oid).as_deref(),
        Some("PRIMARY KEY (id)")
    );
}

#[test]
fn constraintdef_renders_foreign_key_actions() {
    let mut catalog = catalog();
    let parent = relation(&mut catalog, "parent");
    add_column(&mut catalog, parent, "id", Oid::new(23), 1);
    let child = relation(&mut catalog, "child");
    add_column(&mut catalog, child, "parent_id", Oid::new(23), 1);
    let oid = catalog.allocate_oid().expect("constraint oid");
    catalog
        .add_constraint(
            ConstraintEntry::new(
                oid,
                "child_parent_fk",
                PUBLIC_NAMESPACE,
                child,
                ConstraintKind::ForeignKey,
            )
            .unwrap()
            .with_columns(vec![1])
            .with_referenced_relation(parent)
            .with_referenced_columns(vec![1])
            .with_on_delete(ForeignKeyAction::Cascade)
            .with_on_update(ForeignKeyAction::Restrict),
        )
        .expect("add constraint");
    assert_eq!(
        catalog.constraintdef(oid).as_deref(),
        Some(
            "FOREIGN KEY (parent_id) REFERENCES public.parent (id) ON DELETE CASCADE ON UPDATE RESTRICT"
        )
    );
}

#[test]
fn constraintdef_is_none_for_unknown_constraint() {
    let catalog = catalog();
    assert_eq!(catalog.constraintdef(Oid::new(99_999)), None);
}

// ---------------------------------------------------------------------------
// Columns
// ---------------------------------------------------------------------------

#[test]
fn column_default_prefers_pg_attrdef() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "defaults");
    catalog
        .add_attribute(
            table,
            Attribute::new("value", Oid::new(23), 1)
                .unwrap()
                .with_default("attribute_default"),
        )
        .expect("add attribute");
    let row = AuxRow::new(
        PG_ATTRDEF_RELATION,
        vec![
            oid_datum(Oid::new(50_000)),
            oid_datum(table),
            Datum::Int2(1),
            Datum::Text("attrdef_default".into()),
        ],
    )
    .unwrap();
    catalog.add_aux_row(row).expect("add attrdef");
    assert_eq!(
        catalog.column_default(table, 1).as_deref(),
        Some("attrdef_default")
    );
}

#[test]
fn column_default_falls_back_to_the_attribute() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "fallbacks");
    catalog
        .add_attribute(
            table,
            Attribute::new("value", Oid::new(23), 1)
                .unwrap()
                .with_default("42"),
        )
        .expect("add attribute");
    assert_eq!(catalog.column_default(table, 1).as_deref(), Some("42"));
}

#[test]
fn column_definition_formats_flags() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "definitions");
    catalog
        .add_attribute(
            table,
            Attribute::new("value", Oid::new(23), 1)
                .unwrap()
                .with_not_null(true)
                .with_default("42"),
        )
        .expect("add attribute");
    assert_eq!(
        catalog.column_definition(table, 1).as_deref(),
        Some("value integer NOT NULL DEFAULT 42")
    );
}

#[test]
fn column_definition_skips_dropped_columns() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "dropped");
    add_column(&mut catalog, table, "gone", Oid::new(23), 1);
    catalog.drop_attribute(table, 1).expect("drop attribute");
    assert_eq!(catalog.column_definition(table, 1), None);
}

// ---------------------------------------------------------------------------
// Describe
// ---------------------------------------------------------------------------

#[test]
fn describe_relation_aggregates_metadata() {
    let mut catalog = catalog();
    let table = relation(&mut catalog, "described");
    catalog
        .add_attribute(
            table,
            Attribute::new("id", Oid::new(23), 1)
                .unwrap()
                .with_not_null(true),
        )
        .expect("add id");
    add_column(&mut catalog, table, "name", Oid::new(25), 2);
    let index_oid = catalog.allocate_oid().expect("index oid");
    catalog
        .add_index(
            IndexEntry::new(
                index_oid,
                "described_id_idx",
                PUBLIC_NAMESPACE,
                table,
                Oid::new(403),
            )
            .unwrap()
            .with_columns(vec![1]),
        )
        .expect("add index");
    let constraint_oid = catalog.allocate_oid().expect("constraint oid");
    catalog
        .add_constraint(
            ConstraintEntry::new(
                constraint_oid,
                "described_pkey",
                PUBLIC_NAMESPACE,
                table,
                ConstraintKind::PrimaryKey,
            )
            .unwrap()
            .with_columns(vec![1]),
        )
        .expect("add constraint");
    description(
        &mut catalog,
        table,
        PG_CLASS_RELATION,
        0,
        "a described table",
    );
    description(&mut catalog, table, PG_ATTRIBUTE_RELATION, 1, "the id");

    let described = catalog.describe_relation(table).expect("description");
    assert_eq!(described.qualified_name, "public.described");
    assert_eq!(described.kind, RelKind::Table);
    assert_eq!(described.access_method, "heap");
    assert_eq!(described.owner, BOOTSTRAP_SUPERUSER);
    assert_eq!(described.owner_name.as_deref(), Some("postgres"));
    assert_eq!(described.columns.len(), 2);
    assert_eq!(described.columns[0].comment.as_deref(), Some("the id"));
    assert_eq!(described.indexes.len(), 1);
    assert_eq!(described.indexes[0].name, "described_id_idx");
    assert_eq!(described.constraints.len(), 1);
    assert_eq!(described.constraints[0].name, "described_pkey");
    assert_eq!(described.comment.as_deref(), Some("a described table"));
}

#[test]
fn describe_relation_is_none_for_unknown_relation() {
    let catalog = catalog();
    assert_eq!(catalog.describe_relation(Oid::new(99_999)), None);
}

// ---------------------------------------------------------------------------
// Types, functions and quoting
// ---------------------------------------------------------------------------

#[test]
fn type_name_maps_sql_names_and_arrays() {
    let catalog = catalog();
    assert_eq!(catalog.type_name(Oid::new(23)).as_deref(), Some("integer"));
    assert_eq!(
        catalog.type_name(Oid::new(1007)).as_deref(),
        Some("integer[]")
    );
    assert_eq!(catalog.type_name(Oid::new(25)).as_deref(), Some("text"));
    assert_eq!(catalog.type_name(Oid::new(16)).as_deref(), Some("boolean"));
    assert_eq!(
        catalog.type_name(Oid::new(1184)).as_deref(),
        Some("timestamp with time zone")
    );
}

#[test]
fn type_name_is_none_for_unknown_type() {
    let catalog = catalog();
    assert_eq!(catalog.type_name(Oid::new(99_999)), None);
}

#[test]
fn function_signature_formats_arguments() {
    let mut catalog = catalog();
    let oid = catalog.allocate_oid().expect("function oid");
    catalog
        .add_function(
            FunctionEntry::new(
                oid,
                "add_one",
                PG_CATALOG_NAMESPACE,
                BOOTSTRAP_SUPERUSER,
                vec![Oid::new(23), Oid::new(23)],
                Oid::new(23),
                "add_one_impl",
            )
            .unwrap(),
        )
        .expect("add function");
    assert_eq!(
        catalog.function_signature(oid).as_deref(),
        Some("pg_catalog.add_one(integer, integer)")
    );
}

#[test]
fn function_signature_is_none_for_unknown_function() {
    let catalog = catalog();
    assert_eq!(catalog.function_signature(Oid::new(99_999)), None);
}

#[test]
fn quote_ident_edge_cases() {
    assert_eq!(quote_ident("plain_name"), "plain_name");
    assert_eq!(quote_ident("select"), "\"select\"");
    assert_eq!(quote_ident("Mixed"), "\"Mixed\"");
    assert_eq!(quote_ident("has space"), "\"has space\"");
    assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    assert_eq!(quote_ident("9lives"), "\"9lives\"");
    assert_eq!(quote_ident(""), "\"\"");
}
