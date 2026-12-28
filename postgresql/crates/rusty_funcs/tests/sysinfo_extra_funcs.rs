//! Integration tests for system-information, `to_reg*`, Unicode and
//! `to_number` functions.

use rusty_funcs::{FuncError, Registry};
use rusty_types::catalog::{RegClass, RegType};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_INT4, OID_INT8, OID_NAME, OID_NUMERIC, OID_OID, OID_REGCLASS,
    OID_REGCLASS_ARRAY, OID_REGCOLLATION, OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR,
    OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_VOID,
};

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a numeric datum from its text form.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(Numeric::parse(value).unwrap())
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

// ---------------------------------------------------------------------------
// to_reg* helpers
// ---------------------------------------------------------------------------

#[test]
fn to_regclass_resolves_catalogs_and_numeric_oids() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regclass", &[text("pg_class")]),
        Datum::Oid(1259)
    );
    assert_eq!(
        call(&registry, "to_regclass", &[text("pg_catalog.pg_class")]),
        Datum::Oid(1259)
    );
    assert_eq!(
        call(&registry, "to_regclass", &[text("PG_TYPE")]),
        Datum::Oid(1247)
    );
    assert_eq!(
        call(&registry, "to_regclass", &[text("16384")]),
        Datum::Oid(16384)
    );
    assert_eq!(
        call(&registry, "to_regclass", &[text("no_such_table")]),
        Datum::Null
    );
    assert_eq!(call(&registry, "to_regclass", &[text("0")]), Datum::Null);
    assert_eq!(
        registry.lookup("to_regclass", &[OID_TEXT]).unwrap().ret,
        OID_REGCLASS
    );
}

#[test]
fn to_regnamespace_resolves_known_schemas_and_oids() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regnamespace", &[text("pg_catalog")]),
        Datum::Oid(11)
    );
    assert_eq!(
        call(&registry, "to_regnamespace", &[text("public")]),
        Datum::Oid(2200)
    );
    assert_eq!(
        call(&registry, "to_regnamespace", &[text("16384")]),
        Datum::Oid(16384)
    );
    assert_eq!(
        call(&registry, "to_regnamespace", &[text("no_such_schema")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regnamespace", &[OID_TEXT]).unwrap().ret,
        OID_REGNAMESPACE
    );
}

#[test]
fn to_regrole_resolves_postgres_and_numeric_oids() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regrole", &[text("postgres")]),
        Datum::Oid(10)
    );
    assert_eq!(
        call(&registry, "to_regrole", &[text("PG_DATABASE_OWNER")]),
        Datum::Oid(6171)
    );
    assert_eq!(
        call(&registry, "to_regrole", &[text("16384")]),
        Datum::Oid(16384)
    );
    assert_eq!(
        call(&registry, "to_regrole", &[text("no_such_role")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regrole", &[OID_TEXT]).unwrap().ret,
        OID_REGROLE
    );
}

#[test]
fn to_regproc_and_regprocedure_resolve_numeric_oids() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regproc", &[text("1255")]),
        Datum::Oid(1255)
    );
    assert_eq!(
        call(&registry, "to_regproc", &[text("no_such_function")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "to_regprocedure", &[text("2202")]),
        Datum::Oid(2202)
    );
    assert_eq!(
        call(&registry, "to_regprocedure", &[text("no_such_function(int)")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regproc", &[OID_TEXT]).unwrap().ret,
        OID_REGPROC
    );
    assert_eq!(
        registry.lookup("to_regprocedure", &[OID_TEXT]).unwrap().ret,
        OID_REGPROCEDURE
    );
}

#[test]
fn to_regoper_and_regoperator_resolve_numeric_oids() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regoper", &[text("1234")]),
        Datum::Oid(1234)
    );
    assert_eq!(
        call(&registry, "to_regoper", &[text("no_such_operator")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "to_regoperator", &[text("2204")]),
        Datum::Oid(2204)
    );
    assert_eq!(
        call(&registry, "to_regoperator", &[text("+(integer,integer)")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regoper", &[OID_TEXT]).unwrap().ret,
        OID_REGOPER
    );
    assert_eq!(
        registry.lookup("to_regoperator", &[OID_TEXT]).unwrap().ret,
        OID_REGOPERATOR
    );
}

#[test]
fn to_regcollation_resolves_builtin_collations() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regcollation", &[text("default")]),
        Datum::Oid(100)
    );
    assert_eq!(
        call(&registry, "to_regcollation", &[text("C")]),
        Datum::Oid(950)
    );
    assert_eq!(
        call(&registry, "to_regcollation", &[text("POSIX")]),
        Datum::Oid(951)
    );
    assert_eq!(
        call(&registry, "to_regcollation", &[text("no_such_collation")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regcollation", &[OID_TEXT]).unwrap().ret,
        OID_REGCOLLATION
    );
}

#[test]
fn to_regtypemod_parses_type_modifiers() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("numeric(10,2)")]),
        Datum::Int4(655_366)
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("numeric")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("varchar(10)")]),
        Datum::Int4(14)
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("timestamp(3)")]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("integer")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("no_such_type(1)")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "to_regtypemod", &[text("numeric(0,2)")]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("to_regtypemod", &[OID_TEXT]).unwrap().ret,
        OID_INT4
    );
}

// ---------------------------------------------------------------------------
// pg_basetype and encoding helpers
// ---------------------------------------------------------------------------

#[test]
fn pg_basetype_returns_type_oid_unchanged_without_type_catalog() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_basetype", &[Datum::Oid(23)]),
        Datum::Oid(23)
    );
    assert_eq!(
        call(&registry, "pg_basetype", &[Datum::Int4(25)]),
        Datum::Oid(25)
    );
    assert_eq!(
        call(&registry, "pg_basetype", &[Datum::RegType(RegType(1007))]),
        Datum::RegType(RegType(1007))
    );
    assert_eq!(
        registry.lookup("pg_basetype", &[OID_REGTYPE]).unwrap().ret,
        OID_REGTYPE
    );
    assert_eq!(
        registry.lookup("pg_basetype", &[OID_OID]).unwrap().ret,
        OID_OID
    );
}

#[test]
fn pg_client_encoding_and_encoding_max_length() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_client_encoding", &[]),
        text("UTF8")
    );
    assert_eq!(
        registry.lookup("pg_client_encoding", &[]).unwrap().ret,
        OID_NAME
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(6)]),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(0)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(8)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(35)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(39)]),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Int4(999)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_encoding_max_length", &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn unicode_helpers() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "casefold", &[text("Straße")]),
        text("strasse")
    );
    assert_eq!(call(&registry, "casefold", &[text("ﬃ")]), text("ffi"));
    assert_eq!(call(&registry, "casefold", &[text("ABC")]), text("abc"));
    assert_eq!(call(&registry, "casefold", &[Datum::Null]), Datum::Null);

    assert_eq!(call(&registry, "unicode_version", &[]), text("16.0"));
    assert_eq!(call(&registry, "icu_unicode_version", &[]), Datum::Null);

    assert_eq!(
        call(&registry, "unicode_assigned", &[text("hello")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "unicode_assigned", &[text("héllo")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "unicode_assigned", &[text("e\u{0301}")]),
        Datum::Bool(true)
    );
    // U+0378 is an unassigned code point.
    assert_eq!(
        call(&registry, "unicode_assigned", &[text("\u{0378}")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "unicode_assigned", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry.lookup("unicode_assigned", &[OID_TEXT]).unwrap().ret,
        OID_BOOL
    );
}

#[test]
fn pg_collation_for_returns_default_collation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_collation_for", &[text("abc")]),
        text("default")
    );
    assert_eq!(
        call(&registry, "pg_collation_for", &[Datum::Int4(1)]),
        text("default")
    );
    assert_eq!(
        call(&registry, "pg_collation_for", &[Datum::Null]),
        text("default")
    );
    assert_eq!(
        registry
            .lookup("pg_collation_for", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

// ---------------------------------------------------------------------------
// pg_has_role
// ---------------------------------------------------------------------------

#[test]
fn pg_has_role_overloads_return_membership() {
    let registry = Registry::bootstrap();
    // Exact signatures mirror PostgreSQL's six pg_has_role overloads (plus
    // integer-literal convenience overloads).
    for args in [
        &[OID_TEXT, OID_TEXT][..],
        &[OID_OID, OID_TEXT],
        &[OID_TEXT, OID_OID],
        &[OID_OID, OID_OID],
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        &[OID_TEXT, OID_OID, OID_TEXT],
        &[OID_OID, OID_TEXT, OID_TEXT],
        &[OID_OID, OID_OID, OID_TEXT],
        &[OID_INT4, OID_TEXT],
        &[OID_INT4, OID_INT4, OID_TEXT],
    ] {
        let def = registry.lookup("pg_has_role", args).unwrap();
        assert_eq!(def.ret, OID_BOOL, "{args:?}");
    }

    // Two-argument current-user (postgres) forms, text and oid.
    assert_eq!(
        call(&registry, "pg_has_role", &[text("postgres"), text("member")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_has_role", &[text("postgres"), text("MEMBER")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_has_role", &[Datum::Oid(10), text("USAGE")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_has_role", &[Datum::Int4(10), text("SET")]),
        Datum::Bool(true)
    );

    // Three-argument text/name and oid forms.
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("postgres"), text("postgres"), text("member")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[Datum::Oid(10), text("postgres"), text("usage")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("postgres"), Datum::Oid(10), text("set")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[Datum::Oid(10), Datum::Oid(10), text("member")]
        ),
        Datum::Bool(true)
    );
    // Two-argument convenience `(user, role)` pairs.
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("postgres"), Datum::Oid(10)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[Datum::Oid(10), Datum::Oid(10)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("nobody"), Datum::Oid(10)]
        ),
        Datum::Bool(false)
    );

    // Unknown roles (as the role being checked) are not members.
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("nonexistent"), text("member")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[Datum::Oid(99_999), text("member")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("postgres"), text("nonexistent"), text("member")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("nobody"), text("postgres"), text("member")]
        ),
        Datum::Bool(false)
    );
    // A role is always a member of itself.
    assert_eq!(
        call(
            &registry,
            "pg_has_role",
            &[text("custom_role"), text("custom_role"), text("member")]
        ),
        Datum::Bool(true)
    );
    // Strict NULL propagation.
    assert_eq!(
        call(&registry, "pg_has_role", &[Datum::Null, text("member")]),
        Datum::Null
    );
}

#[test]
fn pg_has_role_rejects_invalid_privilege_type() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "pg_has_role",
        &[text("postgres"), text("BOGUS")],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "unrecognized privilege type \"BOGUS\"");

    let error = call_err(
        &registry,
        "pg_has_role",
        &[Datum::Oid(10), text("postgres"), text("nope")],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "unrecognized privilege type \"nope\"");
}

// ---------------------------------------------------------------------------
// Relation / column helpers
// ---------------------------------------------------------------------------

#[test]
fn pg_relation_is_updatable_returns_event_bitmask() {
    let registry = Registry::bootstrap();
    for relation in [
        Datum::Oid(16384),
        Datum::RegClass(RegClass(16384)),
        Datum::Int4(16384),
        text("pg_class"),
    ] {
        assert_eq!(
            call(
                &registry,
                "pg_relation_is_updatable",
                &[relation, Datum::Bool(false)]
            ),
            Datum::Int4(28)
        );
    }
    assert_eq!(
        call(
            &registry,
            "pg_relation_is_updatable",
            &[Datum::Oid(16384), Datum::Bool(true)]
        ),
        Datum::Int4(28)
    );
    assert_eq!(
        call(
            &registry,
            "pg_relation_is_updatable",
            &[Datum::Oid(0), Datum::Bool(false)]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        registry
            .lookup("pg_relation_is_updatable", &[OID_REGCLASS, OID_BOOL])
            .unwrap()
            .ret,
        OID_INT4
    );
}

#[test]
fn pg_column_is_updatable_checks_attnum_and_relation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::Oid(16384), Datum::Int2(1), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::RegClass(RegClass(16384)), Datum::Int2(2), Datum::Bool(true)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::Oid(16384), Datum::Int2(0), Datum::Bool(false)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::Oid(16384), Datum::Int2(-1), Datum::Bool(false)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::Oid(0), Datum::Int2(1), Datum::Bool(false)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_is_updatable",
            &[Datum::Oid(16384), Datum::Int4(3), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        registry
            .lookup("pg_column_is_updatable", &[OID_REGCLASS, OID_INT4, OID_BOOL])
            .unwrap()
            .ret,
        OID_BOOL
    );
}

#[test]
fn row_security_active_is_false_for_text_and_oid() {
    let registry = Registry::bootstrap();
    for arg in [
        text("pg_class"),
        Datum::Oid(16384),
        Datum::RegClass(RegClass(16384)),
        Datum::Int4(16384),
    ] {
        assert_eq!(
            call(&registry, "row_security_active", &[arg]),
            Datum::Bool(false)
        );
    }
    assert_eq!(
        registry.lookup("row_security_active", &[OID_TEXT]).unwrap().ret,
        OID_BOOL
    );
    assert_eq!(
        registry.lookup("row_security_active", &[OID_OID]).unwrap().ret,
        OID_BOOL
    );
}

// ---------------------------------------------------------------------------
// Notification, control, partition and metadata helpers
// ---------------------------------------------------------------------------

#[test]
fn notification_and_control_stubs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_notify", &[text("channel"), text("payload")]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_notify", &[OID_TEXT, OID_TEXT])
            .unwrap()
            .ret,
        OID_VOID
    );
    assert_eq!(call(&registry, "pg_reload_conf", &[]), Datum::Bool(true));
    assert_eq!(
        call(&registry, "pg_rotate_logfile", &[]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "pg_is_wal_replay_paused", &[]),
        Datum::Bool(false)
    );
}

#[test]
fn partition_helpers_return_input_relation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_partition_root", &[Datum::Oid(16384)]),
        Datum::Oid(16384)
    );
    assert_eq!(
        call(
            &registry,
            "pg_partition_root",
            &[Datum::RegClass(RegClass(16384))]
        ),
        Datum::Oid(16384)
    );
    assert_eq!(
        call(&registry, "pg_partition_root", &[text("pg_class")]),
        Datum::Oid(1259)
    );
    assert_eq!(
        call(&registry, "pg_partition_ancestors", &[Datum::Oid(16384)]),
        Datum::Array(vec![Datum::Oid(16384)])
    );
    assert_eq!(
        call(
            &registry,
            "pg_partition_ancestors",
            &[Datum::RegClass(RegClass(16384))]
        ),
        Datum::Array(vec![Datum::Oid(16384)])
    );
    assert_eq!(
        registry.lookup("pg_partition_root", &[OID_REGCLASS]).unwrap().ret,
        OID_REGCLASS
    );
    assert_eq!(
        registry
            .lookup("pg_partition_ancestors", &[OID_REGCLASS])
            .unwrap()
            .ret,
        OID_REGCLASS_ARRAY
    );
}

#[test]
fn sequence_and_filenode_relation_helpers_return_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_sequence_last_value", &[Datum::Oid(16384)]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_sequence_last_value",
            &[Datum::RegClass(RegClass(16384))]
        ),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_sequence_last_value", &[OID_REGCLASS])
            .unwrap()
            .ret,
        OID_INT8
    );
    assert_eq!(
        call(
            &registry,
            "pg_filenode_relation",
            &[Datum::Oid(1663), Datum::Oid(16384)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_filenode_relation",
            &[Datum::Int4(1663), Datum::Int4(16384)]
        ),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_filenode_relation", &[OID_OID, OID_OID])
            .unwrap()
            .ret,
        OID_REGCLASS
    );
}

#[test]
fn function_argument_default_and_column_helpers_return_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_get_function_arg_default",
            &[Datum::Oid(100), Datum::Int4(1)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_get_function_arg_default",
            &[Datum::Int4(100), Datum::Int4(1)]
        ),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_get_function_arg_default", &[OID_OID, OID_INT4])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        call(&registry, "pg_column_compression", &[text("abc")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_column_compression", &[Datum::Int4(1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_column_toast_chunk_id", &[text("abc")]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_column_compression", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        registry
            .lookup("pg_column_toast_chunk_id", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_OID
    );
}

#[test]
fn current_query_getpgusername_and_statistics_visibility() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "current_query", &[]), text(""));
    assert_eq!(
        registry.lookup("current_query", &[]).unwrap().ret,
        OID_TEXT
    );
    assert_eq!(call(&registry, "getpgusername", &[]), text("postgres"));
    assert_eq!(
        registry.lookup("getpgusername", &[]).unwrap().ret,
        OID_NAME
    );
    assert_eq!(
        call(&registry, "pg_statistics_obj_is_visible", &[Datum::Oid(100)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_statistics_obj_is_visible", &[Datum::Int4(100)]),
        Datum::Bool(true)
    );
    assert_eq!(
        registry
            .lookup("pg_statistics_obj_is_visible", &[OID_OID])
            .unwrap()
            .ret,
        OID_BOOL
    );
}

// ---------------------------------------------------------------------------
// to_number
// ---------------------------------------------------------------------------

#[test]
fn to_number_supports_common_templates() {
    let registry = Registry::bootstrap();
    let cases = [
        ("1234", "9999", "1234"),
        ("1,234.56", "9,999.99", "1234.56"),
        ("123.45", "999D99", "123.45"),
        ("-123", "-999", "-123"),
        ("-123", "S999", "-123"),
        ("+123", "S999", "123"),
        ("123-", "999MI", "-123"),
        ("123", "999MI", "123"),
        ("<123>", "999PR", "-123"),
        ("123", "999PR", "123"),
        ("12,454.8-", "99G999D9S", "-12454.8"),
        ("$1,234.56", "L9,999.99", "1234.56"),
        ("1234", "FM9999", "1234"),
        ("123,45", "999D99", "123.45"),
        ("0007", "0000", "7"),
        ("12", "999", "12"),
    ];
    for (input, template, expected) in cases {
        assert_eq!(
            call(&registry, "to_number", &[text(input), text(template)]),
            numeric(expected),
            "to_number({input:?}, {template:?})"
        );
    }
    assert_eq!(
        registry
            .lookup("to_number", &[OID_TEXT, OID_TEXT])
            .unwrap()
            .ret,
        OID_NUMERIC
    );
}

#[test]
fn to_number_reports_invalid_input_and_handles_null() {
    let registry = Registry::bootstrap();
    for (input, template) in [
        ("abc", "9999"),
        ("12.34", "999"),
        ("12x34", "99999"),
        ("<123", "999MI"),
    ] {
        let error = call_err(
            &registry,
            "to_number",
            &[text(input), text(template)],
        );
        assert_eq!(error.sqlstate(), "22P02", "{input:?} {template:?}");
        assert!(
            matches!(error, FuncError::InvalidTextRepresentation(_)),
            "{input:?} {template:?}"
        );
        assert!(
            error
                .to_string()
                .starts_with("invalid input syntax for type numeric:"),
            "{input:?} {template:?}"
        );
    }
    // An empty template returns NULL, matching PostgreSQL's numeric_to_number.
    assert_eq!(
        call(&registry, "to_number", &[text("123"), text("")]),
        Datum::Null
    );
    // Strict NULL propagation.
    assert_eq!(
        call(&registry, "to_number", &[Datum::Null, text("999")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "to_number", &[text("123"), Datum::Null]),
        Datum::Null
    );
    // Invalid template (multiple decimal points) is rejected.
    let error = call_err(
        &registry,
        "to_number",
        &[text("123.45"), text("999.9.9")],
    );
    assert_eq!(error.sqlstate(), "22023");
}
