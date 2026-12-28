//! Integration tests for XML scalar functions and the remaining polymorphic
//! type I/O functions.

use rusty_funcs::{
    FuncError, Registry, set_domain_type_resolver, set_enum_type_resolver,
};
use rusty_types::catalog::{DomainType, EnumType};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_INT4, OID_INT4MULTIRANGE, OID_INT4RANGE, OID_OID, OID_REGCOLLATION,
    OID_REGCONFIG, OID_REGDICTIONARY, OID_REGOPER, OID_REGOPERATOR, OID_REGPROCEDURE, OID_TEXT,
    OID_XML,
};
use rusty_types::range::{Int4Multirange, RangeDatum};
use rusty_types::xml::Xml;

use rusty_funcs::OID_ANY;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds an XML datum containing a well-formed document.
fn xml_document(value: &str) -> Datum {
    Datum::Xml(Xml::parse(value).unwrap())
}

/// Builds an XML datum containing arbitrary XML content.
fn xml_content(value: &str) -> Datum {
    Datum::Xml(Xml::from_content(value).unwrap())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

// ---------------------------------------------------------------------------
// XML scalar functions
// ---------------------------------------------------------------------------

#[test]
fn xml_constructor_parses_content() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "xml", &[text("<a>x</a>")]),
        xml_document("<a>x</a>")
    );
    assert_eq!(
        call(&registry, "xml", &[text("<a/><b/>")]),
        xml_content("<a/><b/>")
    );
    assert_eq!(call(&registry, "xml", &[text("plain text")]), xml_content("plain text"));

    let error = call_err(&registry, "xml", &[text("<a>")]);
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn xmltext_escapes_markup_characters() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "xmltext", &[text("a < b & c > \"d\"")]),
        xml_content("a &lt; b &amp; c &gt; &quot;d&quot;")
    );
    assert_eq!(
        call(
            &registry,
            "xmltext",
            &[text("apostrophe ' and\r\nnewline")]
        ),
        xml_content("apostrophe ' and&#13;\nnewline")
    );
    assert_eq!(call(&registry, "xmltext", &[text("")]), xml_content(""));
}

#[test]
fn xmlcomment_wraps_and_rejects_invalid_comments() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "xmlcomment", &[text("hello")]),
        xml_content("<!--hello-->")
    );
    assert_eq!(call(&registry, "xmlcomment", &[text("")]), xml_content("<!---->"));

    for invalid in ["a--b", "trailing-", "-"] {
        let error = call_err(&registry, "xmlcomment", &[text(invalid)]);
        assert_eq!(error.sqlstate(), "2200S", "{invalid}");
        assert_eq!(error.to_string(), "invalid XML comment", "{invalid}");
    }
}

#[test]
fn xmlconcat2_concatenates_and_ignores_nulls() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "xmlconcat2",
            &[xml_document("<a/>"), xml_document("<b/>")]
        ),
        xml_content("<a/><b/>")
    );
    assert_eq!(
        call(&registry, "xmlconcat2", &[Datum::Null, xml_document("<a/>")]),
        xml_document("<a/>")
    );
    assert_eq!(
        call(&registry, "xmlconcat2", &[xml_document("<a/>"), Datum::Null]),
        xml_document("<a/>")
    );
    assert_eq!(
        call(&registry, "xmlconcat2", &[Datum::Null, Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "xmlconcat2", &[Datum::Null, xml_content("text")]),
        xml_content("text")
    );
}

#[test]
fn xmlvalidate_checks_document_well_formedness() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "xmlvalidate",
            &[xml_document("<a/>"), text("<!ELEMENT a EMPTY>")]
        ),
        Datum::Bool(true)
    );
    // A content fragment without a root element is not a well-formed
    // document, so document validation reports false.
    assert_eq!(
        call(&registry, "xmlvalidate", &[xml_content("text"), text("")]),
        Datum::Bool(false)
    );
    // The function is strict.
    assert_eq!(
        call(&registry, "xmlvalidate", &[Datum::Null, text("")]),
        Datum::Null
    );
}

#[test]
fn xmlexists_evaluates_xpath_existence() {
    let registry = Registry::bootstrap();
    let document = xml_document("<root><a id=\"1\"/><b/></root>");
    assert_eq!(
        call(&registry, "xmlexists", &[text("//a"), document.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "xmlexists", &[text("//missing"), document.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "xmlexists", &[text("/root/b"), document]),
        Datum::Bool(true)
    );
}

// ---------------------------------------------------------------------------
// reg* binary receive / send
// ---------------------------------------------------------------------------

/// Every registered reg* receive/send pair and its type OID.
const REG_PAIRS: &[(&str, &str, u32)] = &[
    ("regprocedurerecv", "regproceduresend", OID_REGPROCEDURE),
    ("regoperrecv", "regopersend", OID_REGOPER),
    ("regoperatorrecv", "regoperatorsend", OID_REGOPERATOR),
    ("regconfigrecv", "regconfigsend", OID_REGCONFIG),
    ("regdictionaryrecv", "regdictionarysend", OID_REGDICTIONARY),
    ("regcollationrecv", "regcollationsend", OID_REGCOLLATION),
];

#[test]
fn remaining_reg_types_binary_roundtrip() {
    let registry = Registry::bootstrap();
    for &(recv_name, send_name, _type_oid) in REG_PAIRS {
        for value in [0u32, 1, 12345, u32::MAX] {
            let encoded = call(&registry, send_name, &[Datum::Oid(value)]);
            assert_eq!(
                encoded,
                Datum::Bytea(value.to_be_bytes().to_vec()),
                "{send_name}({value})"
            );
            let decoded = call(&registry, recv_name, &[encoded]);
            assert_eq!(decoded, Datum::Oid(value), "{recv_name}({value})");
        }

        let error = call_err(&registry, recv_name, &[Datum::Bytea(vec![0, 1])]);
        assert!(matches!(error, FuncError::InvalidTextRepresentation(_)));
        assert_eq!(error.sqlstate(), "22P02", "{recv_name}");
    }
}

// ---------------------------------------------------------------------------
// array_in / array_out / array_recv / array_send
// ---------------------------------------------------------------------------

#[test]
fn array_text_roundtrip() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]);
    let parsed = call(
        &registry,
        "array_in",
        &[text("{1,2,3}"), Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert_eq!(parsed, array);
    assert_eq!(
        call(&registry, "array_out", &[parsed]),
        text("{1,2,3}")
    );

    let nested = call(
        &registry,
        "array_in",
        &[
            text("{{1,2},{3,4}}"),
            Datum::Oid(OID_INT4),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(
        nested,
        Datum::Array(vec![
            Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)]),
            Datum::Array(vec![Datum::Int4(3), Datum::Int4(4)]),
        ])
    );
    assert_eq!(
        call(&registry, "array_out", &[nested]),
        text("{{1,2},{3,4}}")
    );

    let text_array = call(
        &registry,
        "array_in",
        &[
            text("{a,\"b,c\",NULL}"),
            Datum::Oid(OID_TEXT),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(
        text_array,
        Datum::Array(vec![text("a"), text("b,c"), Datum::Null])
    );
    assert_eq!(
        call(&registry, "array_out", &[text_array]),
        text("{a,\"b,c\",NULL}")
    );

    let error = call_err(
        &registry,
        "array_in",
        &[text("{1,2"), Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(
        &registry,
        "array_in",
        &[text("{x}"), Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert_eq!(error.sqlstate(), "22P02");
}

#[test]
fn array_binary_roundtrip() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![
        Datum::Int4(1),
        Datum::Null,
        Datum::Int4(-3),
    ]);
    let encoded = call(&registry, "array_send", &[array.clone()]);
    assert!(matches!(encoded, Datum::Bytea(_)));
    let decoded = call(
        &registry,
        "array_recv",
        &[encoded, Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert_eq!(decoded, array);

    let encoded_text = call(&registry, "array_send", &[Datum::Array(vec![text("a"), text("b")])]);
    assert_eq!(
        call(
            &registry,
            "array_recv",
            &[encoded_text, Datum::Oid(OID_TEXT), Datum::Int4(-1)]
        ),
        Datum::Array(vec![text("a"), text("b")])
    );

    let error = call_err(
        &registry,
        "array_recv",
        &[
            Datum::Bytea(vec![0, 0]),
            Datum::Oid(OID_INT4),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(error.sqlstate(), "22P02");
}

// ---------------------------------------------------------------------------
// enum_in / enum_out / enum_recv / enum_send
// ---------------------------------------------------------------------------

/// Resolves the test enum type by OID or label.
fn resolve_enum(value: &Datum) -> Option<EnumType> {
    let definition = || {
        EnumType::new(
            9000,
            vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()],
        )
        .unwrap()
    };
    match value {
        Datum::Enum { oid, .. } | Datum::Oid(oid) if *oid == 9000 => Some(definition()),
        Datum::Text(label) if ["low", "mid", "high"].contains(&label.as_str()) => {
            Some(definition())
        }
        _ => None,
    }
}

#[test]
fn enum_type_io_uses_hooks() {
    let registry = Registry::bootstrap();
    set_enum_type_resolver(Some(resolve_enum));

    let mid = call(&registry, "enum_in", &[text("mid"), Datum::Oid(9000)]);
    assert_eq!(
        mid,
        Datum::Enum {
            oid: 9000,
            label: "mid".to_owned(),
        }
    );
    assert_eq!(call(&registry, "enum_out", &[mid.clone()]), text("mid"));

    let encoded = call(&registry, "enum_send", &[mid.clone()]);
    assert_eq!(encoded, Datum::Bytea(b"mid".to_vec()));
    assert_eq!(
        call(&registry, "enum_recv", &[encoded, Datum::Oid(9000)]),
        mid
    );

    let error = call_err(&registry, "enum_in", &[text("unknown"), Datum::Oid(9000)]);
    assert!(matches!(error, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(&registry, "enum_in", &[text("unknown"), Datum::Oid(9999)]);
    assert!(matches!(error, FuncError::UndefinedType(_)));
    assert_eq!(error.sqlstate(), "42704");

    let error = call_err(
        &registry,
        "enum_recv",
        &[Datum::Bytea(vec![0xff]), Datum::Oid(9000)],
    );
    assert_eq!(error.sqlstate(), "22P02");

    set_enum_type_resolver(None);
}

// ---------------------------------------------------------------------------
// domain_in / domain_recv
// ---------------------------------------------------------------------------

/// Resolves a NOT NULL int4 domain for the test hook.
fn resolve_domain(value: &Datum) -> Option<DomainType> {
    match value {
        Datum::Int4(_) | Datum::Null => Some(DomainType::new(OID_INT4).with_not_null(true)),
        Datum::Oid(oid) if *oid == 9100 => Some(DomainType::new(OID_INT4).with_not_null(true)),
        _ => None,
    }
}

#[test]
fn domain_type_io_uses_hooks() {
    let registry = Registry::bootstrap();
    set_domain_type_resolver(Some(resolve_domain));

    assert_eq!(
        call(
            &registry,
            "domain_in",
            &[text("42"), Datum::Oid(OID_INT4), Datum::Int4(-1)]
        ),
        Datum::Int4(42)
    );
    // The supplied OID can be a domain OID resolved by the hook.
    assert_eq!(
        call(
            &registry,
            "domain_in",
            &[text("7"), Datum::Oid(9100), Datum::Int4(-1)]
        ),
        Datum::Int4(7)
    );
    let error = call_err(
        &registry,
        "domain_in",
        &[text("abc"), Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert_eq!(error.sqlstate(), "22P02");

    // domain_in is not strict: NULL is checked against the domain.
    let error = call_err(
        &registry,
        "domain_in",
        &[Datum::Null, Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert!(matches!(error, FuncError::InvalidArgument(_)));

    let bytes = 42i32.to_be_bytes().to_vec();
    assert_eq!(
        call(
            &registry,
            "domain_recv",
            &[Datum::Bytea(bytes), Datum::Oid(OID_INT4), Datum::Int4(-1)]
        ),
        Datum::Int4(42)
    );
    let error = call_err(
        &registry,
        "domain_recv",
        &[
            Datum::Bytea(vec![0, 1]),
            Datum::Oid(OID_INT4),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(error.sqlstate(), "22P02");

    set_domain_type_resolver(None);
}

// ---------------------------------------------------------------------------
// range_in / range_out / range_recv / range_send
// ---------------------------------------------------------------------------

#[test]
fn range_type_io_roundtrip() {
    let registry = Registry::bootstrap();
    let range = Datum::Range(Box::new(RangeDatum::Int4("[1,5)".parse().unwrap())));

    let parsed = call(
        &registry,
        "range_in",
        &[
            text("[1,5)"),
            Datum::Oid(OID_INT4RANGE),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(parsed, range);
    assert_eq!(call(&registry, "range_out", &[range.clone()]), text("[1,5)"));

    let encoded = call(&registry, "range_send", &[range.clone()]);
    assert!(matches!(encoded, Datum::Bytea(_)));
    assert_eq!(
        call(
            &registry,
            "range_recv",
            &[
                encoded,
                Datum::Oid(OID_INT4RANGE),
                Datum::Int4(-1),
            ]
        ),
        range
    );

    let error = call_err(
        &registry,
        "range_in",
        &[
            text("[1,"),
            Datum::Oid(OID_INT4RANGE),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(
        &registry,
        "range_in",
        &[text("1"), Datum::Oid(OID_INT4), Datum::Int4(-1)],
    );
    assert!(matches!(error, FuncError::InvalidArgument(_)));
}

// ---------------------------------------------------------------------------
// multirange_in / multirange_out / multirange_recv / multirange_send
// ---------------------------------------------------------------------------

#[test]
fn multirange_type_io_roundtrip() {
    let registry = Registry::bootstrap();
    let multirange = Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Int4(
        "{[1,5),[7,9)}".parse::<Int4Multirange>().unwrap(),
    )));

    let parsed = call(
        &registry,
        "multirange_in",
        &[
            text("{[1,5),[7,9)}"),
            Datum::Oid(OID_INT4MULTIRANGE),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(parsed, multirange);
    assert_eq!(
        call(&registry, "multirange_out", &[multirange.clone()]),
        text("{[1,5),[7,9)}")
    );

    let encoded = call(&registry, "multirange_send", &[multirange.clone()]);
    assert!(matches!(encoded, Datum::Bytea(_)));
    assert_eq!(
        call(
            &registry,
            "multirange_recv",
            &[
                encoded,
                Datum::Oid(OID_INT4MULTIRANGE),
                Datum::Int4(-1),
            ]
        ),
        multirange
    );

    let error = call_err(
        &registry,
        "multirange_in",
        &[
            text("not-a-multirange"),
            Datum::Oid(OID_INT4MULTIRANGE),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(
        &registry,
        "multirange_in",
        &[text("[1,5)"), Datum::Oid(OID_INT4RANGE), Datum::Int4(-1)],
    );
    assert!(matches!(error, FuncError::InvalidArgument(_)));
}

// ---------------------------------------------------------------------------
// Registration sweep
// ---------------------------------------------------------------------------

#[test]
fn every_added_function_is_registered() {
    let registry = Registry::bootstrap();

    let cases: &[(&str, &[u32], u32)] = &[
        ("xml", &[OID_TEXT], OID_XML),
        ("xmltext", &[OID_TEXT], OID_XML),
        ("xmlcomment", &[OID_TEXT], OID_XML),
        ("xmlconcat2", &[OID_XML, OID_XML], OID_XML),
        ("xmlvalidate", &[OID_XML, OID_TEXT], OID_BOOL),
        ("xmlexists", &[OID_TEXT, OID_XML], OID_BOOL),
        (
            "regprocedurerecv",
            &[OID_BYTEA],
            OID_REGPROCEDURE,
        ),
        (
            "regproceduresend",
            &[OID_REGPROCEDURE],
            OID_BYTEA,
        ),
        ("regoperrecv", &[OID_BYTEA], OID_REGOPER),
        ("regopersend", &[OID_REGOPER], OID_BYTEA),
        ("regoperatorrecv", &[OID_BYTEA], OID_REGOPERATOR),
        ("regoperatorsend", &[OID_REGOPERATOR], OID_BYTEA),
        ("regconfigrecv", &[OID_BYTEA], OID_REGCONFIG),
        ("regconfigsend", &[OID_REGCONFIG], OID_BYTEA),
        ("regdictionaryrecv", &[OID_BYTEA], OID_REGDICTIONARY),
        ("regdictionarysend", &[OID_REGDICTIONARY], OID_BYTEA),
        ("regcollationrecv", &[OID_BYTEA], OID_REGCOLLATION),
        ("regcollationsend", &[OID_REGCOLLATION], OID_BYTEA),
        (
            "array_in",
            &[OID_TEXT, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("array_out", &[OID_ANY], OID_TEXT),
        (
            "array_recv",
            &[OID_BYTEA, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("array_send", &[OID_ANY], OID_BYTEA),
        ("enum_in", &[OID_TEXT, OID_OID], OID_ANY),
        ("enum_out", &[OID_ANY], OID_TEXT),
        ("enum_recv", &[OID_BYTEA, OID_OID], OID_ANY),
        ("enum_send", &[OID_ANY], OID_BYTEA),
        (
            "domain_in",
            &[OID_TEXT, OID_OID, OID_INT4],
            OID_ANY,
        ),
        (
            "domain_recv",
            &[OID_BYTEA, OID_OID, OID_INT4],
            OID_ANY,
        ),
        (
            "range_in",
            &[OID_TEXT, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("range_out", &[OID_ANY], OID_TEXT),
        (
            "range_recv",
            &[OID_BYTEA, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("range_send", &[OID_ANY], OID_BYTEA),
        (
            "multirange_in",
            &[OID_TEXT, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("multirange_out", &[OID_ANY], OID_TEXT),
        (
            "multirange_recv",
            &[OID_BYTEA, OID_OID, OID_INT4],
            OID_ANY,
        ),
        ("multirange_send", &[OID_ANY], OID_BYTEA),
    ];

    for &(name, args, ret) in cases {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name} {args:?}: {error}"));
        assert_eq!(definition.name, name, "{name}");
        assert_eq!(definition.args, args, "{name} args");
        assert_eq!(definition.ret, ret, "{name} ret");
    }

    // Strictness matches PostgreSQL for the non-strict functions.
    assert!(!registry.lookup("xmlconcat2", &[OID_XML, OID_XML]).unwrap().strict);
    assert!(
        !registry
            .lookup("domain_in", &[OID_TEXT, OID_OID, OID_INT4])
            .unwrap()
            .strict
    );
    assert!(
        !registry
            .lookup("domain_recv", &[OID_BYTEA, OID_OID, OID_INT4])
            .unwrap()
            .strict
    );
}
