//! Integration tests for the additional window, privilege, sleep, text-search,
//! range, geometry and array function names.

use std::time::{Duration, Instant};

use rusty_funcs::{FuncError, FunctionKind, Implementation, Registry, WindowKind};
use rusty_types::datetime::{Interval, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::geometry::{Box as GeoBox, Circle, Path, Point, Polygon};
use rusty_types::oid::{
    OID_BOOL, OID_BOX, OID_CIRCLE, OID_FLOAT8, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_INTERVAL,
    OID_JSON, OID_JSONB, OID_OID, OID_PATH, OID_POLYGON, OID_TEXT, OID_TIMESTAMPTZ, OID_TSQUERY,
    OID_TSVECTOR,
};
use rusty_types::range::RangeDatum;
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a tsquery datum.
fn tsquery(value: &str) -> Datum {
    Datum::TsQuery(TsQuery::parse(value).unwrap())
}

/// Parses a tsvector datum.
fn tsvector(value: &str) -> Datum {
    Datum::TsVector(TsVector::parse(value).unwrap())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    match registry.call(name, args) {
        Ok(value) => panic!("{name}({args:?}) unexpectedly returned {value:?}"),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// Window function names
// ---------------------------------------------------------------------------

#[test]
fn window_function_names_are_registered() {
    let registry = Registry::bootstrap();
    let cases: &[(&str, &[u32], WindowKind)] = &[
        ("percent_rank", &[], WindowKind::PercentRank),
        ("cume_dist", &[], WindowKind::CumeDist),
        ("ntile", &[OID_INT4], WindowKind::Ntile),
        ("lag", &[OID_INT4], WindowKind::Lag),
        ("lag", &[OID_TEXT, OID_INT4], WindowKind::Lag),
        ("lag", &[OID_INT4, OID_INT4, OID_INT4], WindowKind::Lag),
        ("lead", &[OID_INT4], WindowKind::Lead),
        ("lead", &[OID_TEXT, OID_INT4], WindowKind::Lead),
        ("lead", &[OID_INT8, OID_INT4, OID_INT4], WindowKind::Lead),
        ("first_value", &[OID_INT4], WindowKind::FirstValue),
        ("last_value", &[OID_TEXT], WindowKind::LastValue),
        ("nth_value", &[OID_TEXT, OID_INT4], WindowKind::NthValue),
    ];
    for (name, args, expected) in cases {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name} {args:?}: {error}"));
        assert_eq!(definition.kind, FunctionKind::Window, "{name}");
        match definition.implementation {
            Implementation::Window(kind) => assert_eq!(kind, *expected, "{name}"),
            other => panic!("{name} has unexpected implementation {other:?}"),
        }
    }
    assert_eq!(
        registry.lookup("percent_rank", &[]).unwrap().ret,
        OID_FLOAT8
    );
    assert_eq!(registry.lookup("cume_dist", &[]).unwrap().ret, OID_FLOAT8);
    assert_eq!(registry.lookup("ntile", &[OID_INT4]).unwrap().ret, OID_INT4);
    assert_eq!(
        registry.lookup("lag", &[OID_TEXT]).unwrap().kind,
        FunctionKind::Window
    );
    assert_eq!(
        registry
            .lookup("nth_value", &[OID_INT4, OID_INT4])
            .unwrap()
            .kind,
        FunctionKind::Window
    );
}

#[test]
fn window_functions_are_not_scalar_callable() {
    let registry = Registry::bootstrap();
    for (name, args) in [
        ("percent_rank", vec![]),
        ("cume_dist", vec![]),
        ("ntile", vec![Datum::Int4(2)]),
        ("lag", vec![Datum::Int4(1)]),
        ("lead", vec![Datum::Int4(1), Datum::Int4(1)]),
        ("first_value", vec![Datum::Int4(1)]),
        ("last_value", vec![Datum::Int4(1)]),
        ("nth_value", vec![Datum::Int4(1), Datum::Int4(1)]),
    ] {
        let error = call_err(&registry, name, &args);
        assert!(matches!(error, FuncError::Unsupported(_)), "{name}");
    }
}

// ---------------------------------------------------------------------------
// Privilege functions
// ---------------------------------------------------------------------------

const EXTRA_PRIVILEGE_FUNCTIONS: &[&str] = &[
    "has_foreign_data_wrapper_privilege",
    "has_largeobject_privilege",
    "has_parameter_privilege",
    "has_server_privilege",
    "has_tablespace_privilege",
];

#[test]
fn extra_privilege_functions_are_registered_with_common_overloads() {
    let registry = Registry::bootstrap();
    for name in EXTRA_PRIVILEGE_FUNCTIONS {
        for args in [
            &[OID_TEXT, OID_TEXT][..],
            &[OID_OID, OID_TEXT],
            &[OID_TEXT, OID_TEXT, OID_TEXT],
            &[OID_TEXT, OID_OID, OID_TEXT],
            &[OID_OID, OID_TEXT, OID_TEXT],
            &[OID_OID, OID_OID, OID_TEXT],
        ] {
            let definition = registry
                .lookup(name, args)
                .unwrap_or_else(|error| panic!("{name} {args:?}: {error}"));
            assert_eq!(definition.ret, OID_BOOL, "{name}");
        }
    }
}

#[test]
fn extra_privilege_functions_follow_superuser_semantics() {
    let registry = Registry::bootstrap();
    for name in EXTRA_PRIVILEGE_FUNCTIONS {
        assert_eq!(
            call(&registry, name, &[text("some_object"), text("USAGE")]),
            Datum::Bool(true),
            "{name} two args"
        );
        assert_eq!(
            call(&registry, name, &[Datum::Oid(16384), text("USAGE")]),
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
                &[text("postgres"), Datum::Oid(16384), text("USAGE")]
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
                &[text("some_role"), text("some_object"), text("USAGE")]
            ),
            Datum::Bool(false),
            "{name} unknown role"
        );
        assert_eq!(
            call(&registry, name, &[text(""), text("USAGE")]),
            Datum::Bool(false),
            "{name} unknown object"
        );
        assert_eq!(
            call(
                &registry,
                name,
                &[Datum::Null, text("some_object"), text("USAGE")]
            ),
            Datum::Null,
            "{name} strict"
        );
        let error = call_err(&registry, name, &[text("some_object"), text("BOGUS")]);
        assert_eq!(error.sqlstate(), "22023", "{name} invalid keyword");
    }
    assert_eq!(
        call(
            &registry,
            "has_server_privilege",
            &[text("postgres"), text("s1"), text("USAGE")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "has_largeobject_privilege",
            &[Datum::Oid(10), Datum::Oid(1234), text("SELECT")]
        ),
        Datum::Bool(true)
    );
}

// ---------------------------------------------------------------------------
// Sleep functions
// ---------------------------------------------------------------------------

#[test]
fn sleep_functions_return_void_and_complete() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("pg_sleep", &[OID_FLOAT8]).unwrap().kind,
        FunctionKind::Scalar
    );
    assert_eq!(
        registry
            .lookup("pg_sleep_for", &[OID_INTERVAL])
            .unwrap()
            .kind,
        FunctionKind::Scalar
    );
    assert_eq!(
        registry
            .lookup("pg_sleep_until", &[OID_TIMESTAMPTZ])
            .unwrap()
            .kind,
        FunctionKind::Scalar
    );

    let started = Instant::now();
    assert_eq!(
        call(&registry, "pg_sleep", &[Datum::Float8(0.01)]),
        Datum::Null
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(started.elapsed() >= Duration::from_millis(5));

    let started = Instant::now();
    assert_eq!(
        call(
            &registry,
            "pg_sleep_for",
            &[Datum::Interval(Interval::parse("1 millisecond").unwrap())]
        ),
        Datum::Null
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    assert_eq!(
        call(
            &registry,
            "pg_sleep_until",
            &[Datum::TimestampTz(TimestampTz::POSTGRES_EPOCH)]
        ),
        Datum::Null
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    // Zero durations return immediately.
    assert_eq!(
        call(&registry, "pg_sleep", &[Datum::Float8(0.0)]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_sleep_for",
            &[Datum::Interval(Interval::new(0, 0, 0))]
        ),
        Datum::Null
    );
}

#[test]
fn sleep_functions_reject_negative_and_invalid_durations() {
    let registry = Registry::bootstrap();
    for args in [
        vec![Datum::Float8(-1.0)],
        vec![Datum::Float8(f64::NAN)],
        vec![Datum::Float8(f64::INFINITY)],
    ] {
        let error = call_err(&registry, "pg_sleep", &args);
        assert_eq!(error.sqlstate(), "22023");
    }
    let error = call_err(
        &registry,
        "pg_sleep_for",
        &[Datum::Interval(Interval::new(0, 0, -1))],
    );
    assert_eq!(error.sqlstate(), "22023");
    let error = call_err(
        &registry,
        "pg_sleep_until",
        &[Datum::TimestampTz(TimestampTz::INFINITY)],
    );
    assert_eq!(error.sqlstate(), "22023");
}

// ---------------------------------------------------------------------------
// Text search helpers
// ---------------------------------------------------------------------------

#[test]
fn querytree_returns_indexable_tsquery_text() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("querytree", &[OID_TSQUERY]).unwrap().ret,
        OID_TEXT
    );
    assert_eq!(
        call(&registry, "querytree", &[tsquery("'foo' & 'bar'")]),
        text("'foo' & 'bar'")
    );
    assert_eq!(
        call(&registry, "querytree", &[tsquery("'foo' & !'bar'")]),
        text("'foo'")
    );
    assert_eq!(
        call(&registry, "querytree", &[tsquery("!'foo'")]),
        text("T")
    );
    assert_eq!(
        call(&registry, "querytree", &[tsquery("'foo' | !'bar'")]),
        text("T")
    );
    assert_eq!(
        call(&registry, "querytree", &[tsquery("'foo' <-> 'bar'")]),
        text("'foo' <-> 'bar'")
    );
    assert_eq!(
        call(&registry, "querytree", &[Datum::TsQuery(TsQuery::Empty)]),
        text("")
    );
    // PostgreSQL keeps lexeme weights and prefix markers in querytree output.
    assert_eq!(
        call(&registry, "querytree", &[tsquery("'foo':AB & 'bar':*")]),
        text("'foo':AB & 'bar':*")
    );
}

#[test]
fn tsq_mcontains_and_mcontained_compare_lexeme_sets() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .lookup("tsq_mcontains", &[OID_TSQUERY, OID_TSQUERY])
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup("tsq_mcontained", &[OID_TSQUERY, OID_TSQUERY])
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        call(
            &registry,
            "tsq_mcontains",
            &[tsquery("'foo' & 'bar'"), tsquery("'foo'")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "tsq_mcontains",
            &[tsquery("'foo' & 'bar'"), tsquery("'foo' & 'baz'")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "tsq_mcontains",
            &[tsquery("'foo':A & 'bar'"), tsquery("'foo' & 'foo'")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "tsq_mcontained",
            &[tsquery("'foo'"), tsquery("'foo' & 'bar'")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "tsq_mcontained",
            &[tsquery("'foo' & 'baz'"), tsquery("'foo' & 'bar'")]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn ts_rewrite_replaces_matching_query_subtrees() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .lookup("ts_rewrite", &[OID_TSQUERY, OID_TSQUERY, OID_TSQUERY])
            .unwrap()
            .ret,
        OID_TSQUERY
    );
    assert_eq!(
        call(
            &registry,
            "ts_rewrite",
            &[tsquery("'a' & 'b'"), tsquery("'a'"), tsquery("'c'")]
        ),
        tsquery("'c' & 'b'")
    );
    assert_eq!(
        call(
            &registry,
            "ts_rewrite",
            &[
                tsquery("'a' & 'b' & 'c'"),
                tsquery("'b' & 'c'"),
                tsquery("'x'")
            ]
        ),
        tsquery("'a' & 'x'")
    );
    assert_eq!(
        call(
            &registry,
            "ts_rewrite",
            &[
                tsquery("'a' & 'b'"),
                tsquery("'a'"),
                Datum::TsQuery(TsQuery::Empty)
            ]
        ),
        tsquery("'b'")
    );
    assert_eq!(
        call(
            &registry,
            "ts_rewrite",
            &[tsquery("'a':AB & 'b'"), tsquery("'a'"), tsquery("'c'")]
        ),
        tsquery("'c' & 'b'")
    );
    assert_eq!(
        call(
            &registry,
            "ts_rewrite",
            &[tsquery("'a' & 'b'"), tsquery("'z'"), tsquery("'c'")]
        ),
        tsquery("'a' & 'b'")
    );
}

#[test]
fn json_to_tsvector_extracts_json_tokens() {
    let registry = Registry::bootstrap();
    let json = Datum::Json(r#"{"a": "The Fat Rats", "b": 123}"#.to_owned());
    let jsonb = Datum::Jsonb(r#"{"a": "The Fat Rats", "b": 123}"#.to_owned());
    let all = tsvector("'123':6 'a':1 'b':5 'fat':3 'rats':4 'the':2");
    assert_eq!(
        registry
            .lookup("json_to_tsvector", &[OID_JSON])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
    assert_eq!(
        registry
            .lookup("json_to_tsvector", &[OID_TEXT, OID_JSON])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
    assert_eq!(
        registry
            .lookup("json_to_tsvector", &[OID_JSON, OID_JSONB])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
    assert_eq!(
        registry
            .lookup("jsonb_to_tsvector", &[OID_JSONB])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
    assert_eq!(call(&registry, "json_to_tsvector", &[json.clone()]), all);
    assert_eq!(
        call(
            &registry,
            "json_to_tsvector",
            &[text("simple"), json.clone()]
        ),
        all
    );
    assert_eq!(call(&registry, "jsonb_to_tsvector", &[jsonb.clone()]), all);
    assert_eq!(
        call(
            &registry,
            "jsonb_to_tsvector",
            &[text("simple"), jsonb.clone()]
        ),
        all
    );

    let filter = Datum::Array(vec![text("string"), text("numeric")]);
    assert_eq!(
        call(
            &registry,
            "json_to_tsvector",
            &[json.clone(), filter.clone()]
        ),
        tsvector("'123':4 'fat':2 'rats':3 'the':1")
    );
    assert_eq!(
        call(
            &registry,
            "json_to_tsvector",
            &[text("simple"), json.clone(), filter.clone()]
        ),
        tsvector("'123':4 'fat':2 'rats':3 'the':1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_to_tsvector",
            &[jsonb.clone(), filter.clone()]
        ),
        tsvector("'123':4 'fat':2 'rats':3 'the':1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_to_tsvector",
            &[text("simple"), jsonb.clone(), filter]
        ),
        tsvector("'123':4 'fat':2 'rats':3 'the':1")
    );

    let key_filter = Datum::Array(vec![text("key")]);
    assert_eq!(
        call(&registry, "json_to_tsvector", &[json.clone(), key_filter]),
        tsvector("'a':1 'b':2")
    );
    let json_filter = Datum::Jsonb(r#"["string"]"#.to_owned());
    assert_eq!(
        call(&registry, "json_to_tsvector", &[json, json_filter]),
        tsvector("'fat':2 'rats':3 'the':1")
    );
    let boolean_json = Datum::Json(r#"{"flag": true}"#.to_owned());
    let boolean_filter = Datum::Array(vec![text("boolean")]);
    assert_eq!(
        call(
            &registry,
            "json_to_tsvector",
            &[boolean_json, boolean_filter]
        ),
        tsvector("'true':1")
    );

    let error = call_err(
        &registry,
        "json_to_tsvector",
        &[
            Datum::Json("{}".to_owned()),
            Datum::Array(vec![text("bogus")]),
        ],
    );
    assert_eq!(error.sqlstate(), "22023");
}

// ---------------------------------------------------------------------------
// Range and geometry helpers
// ---------------------------------------------------------------------------

fn int4range(value: &str) -> Datum {
    Datum::Range(Box::new(RangeDatum::Int4(value.parse().unwrap())))
}

#[test]
fn lower_inf_and_upper_inf_report_unbounded_endpoints() {
    let registry = Registry::bootstrap();
    for name in ["lower_inf", "upper_inf"] {
        assert_eq!(
            registry.lookup(name, &[OID_INT4]).unwrap().ret,
            OID_BOOL,
            "{name}"
        );
    }
    let cases: &[(&str, bool, bool)] = &[
        ("[1,2)", false, false),
        ("(,5]", true, false),
        ("[1,)", false, true),
        ("(,)", true, true),
        ("empty", false, false),
    ];
    for (range, lower, upper) in cases {
        let value = int4range(range);
        assert_eq!(
            call(&registry, "lower_inf", std::slice::from_ref(&value)),
            Datum::Bool(*lower),
            "lower_inf({range})"
        );
        assert_eq!(
            call(&registry, "upper_inf", std::slice::from_ref(&value)),
            Datum::Bool(*upper),
            "upper_inf({range})"
        );
    }
    let error = call_err(&registry, "lower_inf", &[Datum::Int4(1)]);
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn npoints_counts_points_for_geometric_types() {
    let registry = Registry::bootstrap();
    for oid in [OID_BOX, OID_PATH, OID_POLYGON, OID_CIRCLE] {
        let def = registry
            .lookup("npoints", &[oid])
            .unwrap_or_else(|error| panic!("npoints({oid}): {error}"));
        assert_eq!(def.ret, OID_INT4);
        assert_eq!(def.args, &[oid]);
    }
    let rectangle = Datum::Box(GeoBox::new(Point::new(0.0, 0.0), Point::new(2.0, 2.0)));
    assert_eq!(call(&registry, "npoints", &[rectangle]), Datum::Int4(2));
    let path = Datum::Path(Path::new(
        vec![
            Point::new(0.0, 0.0),
            Point::new(1.0, 1.0),
            Point::new(2.0, 0.0),
        ],
        false,
    ));
    assert_eq!(call(&registry, "npoints", &[path]), Datum::Int4(3));
    let polygon = Datum::Polygon(Polygon(vec![
        Point::new(0.0, 0.0),
        Point::new(1.0, 1.0),
        Point::new(2.0, 0.0),
    ]));
    assert_eq!(call(&registry, "npoints", &[polygon]), Datum::Int4(3));
    let circle = Datum::Circle(Circle::new(Point::new(0.0, 0.0), 2.0).unwrap());
    assert_eq!(call(&registry, "npoints", &[circle]), Datum::Int4(1));
    let error = call_err(&registry, "npoints", &[Datum::Int4(1)]);
    assert!(matches!(error, FuncError::UndefinedFunction { .. }));
}

// ---------------------------------------------------------------------------
// Array helpers
// ---------------------------------------------------------------------------

fn int_array(values: &[i32]) -> Datum {
    Datum::Array(values.iter().map(|value| Datum::Int4(*value)).collect())
}

fn text_array(values: &[&str]) -> Datum {
    Datum::Array(values.iter().map(|value| text(value)).collect())
}

#[test]
fn array_larger_and_smaller_compare_lexicographically() {
    let registry = Registry::bootstrap();
    for name in ["array_larger", "array_smaller"] {
        assert!(
            registry
                .lookup(name, &[OID_INT4_ARRAY, OID_INT4_ARRAY])
                .is_ok()
        );
    }
    assert_eq!(
        call(
            &registry,
            "array_larger",
            &[int_array(&[1, 2]), int_array(&[1, 3])]
        ),
        int_array(&[1, 3])
    );
    assert_eq!(
        call(
            &registry,
            "array_smaller",
            &[int_array(&[1, 2]), int_array(&[1, 3])]
        ),
        int_array(&[1, 2])
    );
    assert_eq!(
        call(
            &registry,
            "array_larger",
            &[text_array(&["a", "b"]), text_array(&["a", "c"])]
        ),
        text_array(&["a", "c"])
    );
    assert_eq!(
        call(
            &registry,
            "array_smaller",
            &[text_array(&["a", "c"]), text_array(&["a", "b"])]
        ),
        text_array(&["a", "b"])
    );
    // Prefix arrays compare shorter before longer.
    assert_eq!(
        call(
            &registry,
            "array_larger",
            &[int_array(&[1, 2]), int_array(&[1, 2, 0])]
        ),
        int_array(&[1, 2, 0])
    );
    // PostgreSQL returns the second argument when the arrays are equal.
    assert_eq!(
        call(
            &registry,
            "array_smaller",
            &[int_array(&[1, 2]), int_array(&[1, 2])]
        ),
        int_array(&[1, 2])
    );
    let error = call_err(&registry, "array_larger", &[Datum::Int4(1), Datum::Int4(2)]);
    assert_eq!(error.sqlstate(), "22023");
}
