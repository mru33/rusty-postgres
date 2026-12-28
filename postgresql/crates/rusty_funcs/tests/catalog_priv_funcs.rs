//! Integration tests for privilege checks, relation/database size helpers and
//! `pg_get_keywords`.

use rusty_funcs::{FuncError, Registry};
use rusty_types::catalog::RegClass;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT8, OID_OID, OID_TEXT, OID_TEXT_ARRAY};

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// The privilege functions that use the standard `(object, privilege)` and
/// `(user, object, privilege)` overloads.
const GENERIC_PRIVILEGE_FUNCTIONS: &[&str] = &[
    "has_table_privilege",
    "has_schema_privilege",
    "has_database_privilege",
    "has_function_privilege",
    "has_any_column_privilege",
    "has_sequence_privilege",
    "has_type_privilege",
    "has_language_privilege",
];

/// Every privilege function, including the column-specific one.
const ALL_PRIVILEGE_FUNCTIONS: &[&str] = &[
    "has_table_privilege",
    "has_schema_privilege",
    "has_database_privilege",
    "has_function_privilege",
    "has_column_privilege",
    "has_any_column_privilege",
    "has_sequence_privilege",
    "has_type_privilege",
    "has_language_privilege",
];

#[test]
fn privilege_functions_are_registered_with_common_overloads() {
    let registry = Registry::bootstrap();
    for name in GENERIC_PRIVILEGE_FUNCTIONS {
        for args in [
            &[OID_TEXT, OID_TEXT][..],
            &[OID_OID, OID_TEXT],
            &[OID_TEXT, OID_TEXT, OID_TEXT],
            &[OID_TEXT, OID_OID, OID_TEXT],
            &[OID_OID, OID_TEXT, OID_TEXT],
            &[OID_OID, OID_OID, OID_TEXT],
        ] {
            let def = registry
                .lookup(name, args)
                .unwrap_or_else(|error| panic!("{name} {args:?}: {error}"));
            assert_eq!(def.ret, OID_BOOL, "{name}");
        }
    }
    for args in [
        &[OID_TEXT, OID_TEXT, OID_TEXT][..],
        &[OID_OID, OID_TEXT, OID_TEXT],
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_TEXT],
        &[OID_TEXT, OID_OID, OID_TEXT, OID_TEXT],
        &[OID_OID, OID_TEXT, OID_TEXT, OID_TEXT],
        &[OID_OID, OID_OID, OID_TEXT, OID_TEXT],
    ] {
        let def = registry.lookup("has_column_privilege", args).unwrap();
        assert_eq!(def.ret, OID_BOOL);
    }
}

#[test]
fn privilege_functions_return_true_for_bootstrap_superuser() {
    let registry = Registry::bootstrap();
    for name in GENERIC_PRIVILEGE_FUNCTIONS {
        assert_eq!(
            call(&registry, name, &[text("some_object"), text("USAGE")]),
            Datum::Bool(true),
            "{name} text object"
        );
        assert_eq!(
            call(&registry, name, &[Datum::Oid(16384), text("SELECT")]),
            Datum::Bool(true),
            "{name} oid object"
        );
        assert_eq!(
            call(
                &registry,
                name,
                &[text("postgres"), text("some_object"), text("USAGE")]
            ),
            Datum::Bool(true),
            "{name} text user"
        );
        assert_eq!(
            call(
                &registry,
                name,
                &[text("postgres"), Datum::Oid(16384), text("SELECT")]
            ),
            Datum::Bool(true),
            "{name} text user oid object"
        );
        assert_eq!(
            call(
                &registry,
                name,
                &[Datum::Oid(10), text("some_object"), text("USAGE")]
            ),
            Datum::Bool(true),
            "{name} oid user"
        );
        assert_eq!(
            call(
                &registry,
                name,
                &[Datum::Oid(10), Datum::Oid(16384), text("SELECT")]
            ),
            Datum::Bool(true),
            "{name} oid user oid object"
        );
    }

    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[text("t"), text("c"), text("SELECT")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[Datum::Oid(16384), text("c"), text("SELECT")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[text("postgres"), text("t"), text("c"), text("SELECT")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[
                text("postgres"),
                Datum::Oid(16384),
                text("c"),
                text("SELECT")
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[Datum::Oid(10), text("t"), text("c"), text("SELECT")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[Datum::Oid(10), Datum::Oid(16384), text("c"), text("SELECT")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn privilege_keywords_are_validated_case_insensitively() {
    let registry = Registry::bootstrap();
    let all = "select, INSERT, update, delete, truncate, references, trigger, \
               create, connect, temporary, execute, usage, set, alter system, maintain";
    assert_eq!(
        call(&registry, "has_table_privilege", &[text("t"), text(all)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_table_privilege",
            &[text("t"), text("select, insert")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_database_privilege",
            &[text("postgres"), text("CONNECT")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_schema_privilege",
            &[text("public"), text("USAGE, create")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_language_privilege",
            &[text("plpgsql"), text("usage")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn invalid_privilege_keyword_reports_invalid_parameter_value() {
    let registry = Registry::bootstrap();
    for name in ALL_PRIVILEGE_FUNCTIONS {
        let args = if *name == "has_column_privilege" {
            vec![text("t"), text("c"), text("BOGUS")]
        } else {
            vec![text("t"), text("BOGUS")]
        };
        let error = call_err(&registry, name, &args);
        assert_eq!(error.sqlstate(), "22023", "{name}");
        assert_eq!(
            error,
            FuncError::InvalidArgument("unrecognized privilege type \"BOGUS\"".to_owned()),
            "{name}"
        );
    }

    let error = call_err(
        &registry,
        "has_table_privilege",
        &[text("t"), text("SELECT, nope")],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "unrecognized privilege type \"nope\"");
}

#[test]
fn unknown_roles_and_objects_have_no_privileges() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "has_table_privilege",
            &[text("some_role"), text("t"), text("SELECT")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_table_privilege",
            &[Datum::Oid(9999), text("t"), text("SELECT")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_table_privilege",
            &[Datum::Oid(0), text("SELECT")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_table_privilege",
            &[text(""), text("SELECT")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_schema_privilege",
            &[text("postgres"), text("0"), text("USAGE")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[text("t"), text(""), text("SELECT")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "has_column_privilege",
            &[text("nobody"), text("t"), text("c"), text("SELECT")]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn privilege_functions_are_strict_on_null() {
    let registry = Registry::bootstrap();
    for name in ALL_PRIVILEGE_FUNCTIONS {
        let args = if *name == "has_column_privilege" {
            vec![Datum::Null, text("c"), text("SELECT")]
        } else {
            vec![Datum::Null, text("SELECT")]
        };
        assert_eq!(call(&registry, name, &args), Datum::Null, "{name}");
    }
}

#[test]
fn size_functions_are_registered_and_handle_missing_storage() {
    let registry = Registry::bootstrap();
    for name in [
        "pg_total_relation_size",
        "pg_database_size",
        "pg_table_size",
        "pg_indexes_size",
    ] {
        assert_eq!(registry.lookup(name, &[OID_TEXT]).unwrap().ret, OID_INT8);
        assert_eq!(registry.lookup(name, &[OID_OID]).unwrap().ret, OID_INT8);
        // A known non-zero OID reaches the server-owned storage layer.
        assert_eq!(
            call(&registry, name, &[Datum::Oid(1)]),
            Datum::Null,
            "{name}"
        );
        if name != "pg_database_size" {
            assert_eq!(
                call(&registry, name, &[Datum::RegClass(RegClass(1))]),
                Datum::Null,
                "{name}"
            );
        }
        // Unknown/unresolvable relations fall back to zero bytes.
        assert_eq!(
            call(&registry, name, &[Datum::Oid(0)]),
            Datum::Int8(0),
            "{name}"
        );
        assert_eq!(
            call(&registry, name, &[text("t")]),
            Datum::Int8(0),
            "{name}"
        );
    }
    assert_eq!(
        registry
            .lookup("pg_relation_size", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_INT8
    );
    assert_eq!(
        call(&registry, "pg_relation_size", &[Datum::Oid(1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_relation_size", &[text("t")]),
        Datum::Int8(0)
    );
}

#[test]
fn pg_get_keywords_returns_the_keyword_list() {
    let registry = Registry::bootstrap();
    let def = registry.lookup("pg_get_keywords", &[]).unwrap();
    assert_eq!(def.ret, OID_TEXT_ARRAY);
    let value = registry.call("pg_get_keywords", &[]).unwrap();
    let Datum::Array(items) = value else {
        panic!("expected text array");
    };
    assert!(items.len() > 100);
    let words: Vec<&str> = items
        .iter()
        .map(|item| match item {
            Datum::Text(word) => word.as_str(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    for keyword in ["select", "from", "where", "window", "merge", "maintain"] {
        assert!(words.contains(&keyword), "missing keyword {keyword}");
    }
    assert!(words.windows(2).all(|pair| pair[0] < pair[1]));
}
