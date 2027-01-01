//! Integration tests for the extended string, array, aggregate, date/time and
//! math built-ins.

use std::f64::consts::PI;

use rusty_funcs::{AggregateKind, AggregateState, FuncError, Registry};
use rusty_types::datetime::Interval;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
}

/// Builds an int4 array.
fn int_array(values: &[i32]) -> Datum {
    Datum::Array(values.iter().map(|value| Datum::Int4(*value)).collect())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// Runs an aggregate over rows.
fn aggregate(kind: AggregateKind, rows: &[&[Datum]]) -> Datum {
    let mut state = AggregateState::init(kind);
    for row in rows {
        state.accumulate(row).unwrap();
    }
    state.finalize().unwrap()
}

/// Runs a one-argument aggregate over values.
fn aggregate_values(kind: AggregateKind, values: &[Datum]) -> Datum {
    let mut state = AggregateState::init(kind);
    for value in values {
        state.accumulate(std::slice::from_ref(value)).unwrap();
    }
    state.finalize().unwrap()
}

/// Runs a percentile aggregate.
fn percentile(kind: AggregateKind, values: &[Datum], fraction: f64) -> Datum {
    let mut state = AggregateState::init(kind);
    for value in values {
        state
            .accumulate(&[value.clone(), Datum::Float8(fraction)])
            .unwrap();
    }
    state.finalize().unwrap()
}

// ---------------------------------------------------------------------------
// String functions
// ---------------------------------------------------------------------------

#[test]
fn substring_and_substr_forms() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "substr",
            &[text("abcdef"), Datum::Int4(2), Datum::Int4(3)]
        ),
        text("bcd")
    );
    assert_eq!(
        call(&registry, "substr", &[text("abcdef"), Datum::Int4(3)]),
        text("cdef")
    );
    assert_eq!(
        call(&registry, "substring", &[text("foobar"), text("b(.)")]),
        text("a")
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[text("a%b"), text("a#%b"), text("#")]
        ),
        text("a%b")
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[text("axx"), text("a#%b"), text("#")]
        ),
        Datum::Null
    );
}

#[test]
fn overlay_replaces_a_span() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("Txxxxas"), text("hom"), Datum::Int4(2), Datum::Int4(4)]
        ),
        text("Thomas")
    );
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("abc"), text("XY"), Datum::Int4(2)]
        ),
        text("aXY")
    );
    // Zero-length spans insert without deleting.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("abcdef"), text("X"), Datum::Int4(2), Datum::Int4(0)]
        ),
        text("aXbcdef")
    );
    // A start past the end appends the replacement.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("abcdef"), text("X"), Datum::Int4(100), Datum::Int4(2)]
        ),
        text("abcdefX")
    );
    // The length defaults to the replacement length.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("abcdef"), text("XYZ"), Datum::Int4(3)]
        ),
        text("abXYZf")
    );
}

#[test]
fn overlay_negative_length_moves_suffix_start() {
    let registry = Registry::bootstrap();
    // PostgreSQL does not reject a negative FOR length: it shifts the suffix
    // start backwards, so the original tail is retained.
    let cases: &[(&str, &str, i32, i32, &str)] = &[
        ("hello", "x", 2, -1, "hxhello"),
        ("hello", "x", 2, -10, "hxhello"),
        ("hello", "x", 1, -1, "xhello"),
        ("abcdef", "X", 2, -5, "aXabcdef"),
        // Character positions, not bytes, drive the suffix start.
        ("あいうえお", "X", 2, -1, "あXあいうえお"),
    ];
    for (source, replacement, start, length, expected) in cases {
        assert_eq!(
            call(
                &registry,
                "overlay",
                &[
                    text(source),
                    text(replacement),
                    Datum::Int4(*start),
                    Datum::Int4(*length)
                ]
            ),
            text(expected),
            "overlay({source}, {replacement}, {start}, {length})"
        );
    }
}

#[test]
fn overlay_non_positive_start_reports_substring_sqlstate() {
    let registry = Registry::bootstrap();
    for start in [0, -1, -2, i32::MIN] {
        let err = call_err(
            &registry,
            "overlay",
            &[
                text("hello"),
                text("x"),
                Datum::Int4(start),
                Datum::Int4(3),
            ],
        );
        assert_eq!(err.sqlstate(), "22011", "start {start}");
        assert_eq!(
            err.to_string(),
            "negative substring length not allowed",
            "start {start}"
        );
    }
    // The three-argument form applies the same check.
    let err = call_err(
        &registry,
        "overlay",
        &[text("hello"), text("x"), Datum::Int4(-2)],
    );
    assert_eq!(err.sqlstate(), "22011");
    assert_eq!(err.to_string(), "negative substring length not allowed");
}

#[test]
fn overlay_start_length_overflow_reports_numeric_out_of_range() {
    let registry = Registry::bootstrap();
    for (start, length) in [
        (2_000_000_000, 2_000_000_000),
        (i32::MAX, 1),
        (1, i32::MAX),
        (i32::MAX, i32::MAX),
    ] {
        let err = call_err(
            &registry,
            "overlay",
            &[
                text("abcdef"),
                text("X"),
                Datum::Int4(start),
                Datum::Int4(length),
            ],
        );
        assert_eq!(err.sqlstate(), "22003", "{start} + {length}");
        assert_eq!(err.to_string(), "integer out of range");
    }
}

#[test]
fn translate_maps_and_deletes_characters() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "translate",
            &[text("12345"), text("143"), text("ax")]
        ),
        text("a2x5")
    );
}

#[test]
fn regexp_count_instr_substr_like() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "regexp_count", &[text("abcabc"), text("b")]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "regexp_count",
            &[text("abcabc"), text("b"), text(""), Datum::Int4(4)]
        ),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "regexp_instr", &[text("abcabc"), text("b")]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "regexp_instr",
            &[
                text("abcabc"),
                text("b"),
                text(""),
                Datum::Int4(1),
                Datum::Int4(2)
            ]
        ),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "regexp_instr", &[text("abc"), text("z")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "regexp_substr", &[text("foobar"), text("o+")]),
        text("oo")
    );
    assert_eq!(
        call(
            &registry,
            "regexp_substr",
            &[text("foobar"), text("o+"), text(""), Datum::Int4(3)]
        ),
        text("o")
    );
    assert_eq!(
        call(
            &registry,
            "regexp_like",
            &[text("ABC"), text("abc"), text("i")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn normalization_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "normalize", &[text("e\u{301}")]), text("é"));
    assert_eq!(
        call(&registry, "is_normalized", &[text("é")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "is_normalized", &[text("e\u{301}")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "is_normalized", &[text("e\u{301}"), text("NFD")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "normalize", &[text("ﬁ"), text("NFKC")]),
        text("fi")
    );
    assert!(matches!(
        call_err(&registry, "normalize", &[text("x"), text("NFX")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn bit_length_for_text_and_bytea() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "bit_length", &[text("ab")]),
        Datum::Int4(16)
    );
    assert_eq!(
        call(&registry, "bit_length", &[Datum::Bytea(vec![0, 255])]),
        Datum::Int4(16)
    );
}

#[test]
fn bytea_functions() {
    let registry = Registry::bootstrap();
    let value = Datum::Bytea(vec![0x12, 0x34, 0x56]);
    assert_eq!(
        call(
            &registry,
            "substring",
            &[value.clone(), Datum::Int4(2), Datum::Int4(2)]
        ),
        Datum::Bytea(vec![0x34, 0x56])
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[value.clone(), Datum::Int4(0), Datum::Int4(2)]
        ),
        Datum::Bytea(vec![0x12])
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[value.clone(), Datum::Int4(-2), Datum::Int4(2)]
        ),
        Datum::Bytea(Vec::new())
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[value.clone(), Datum::Int4(10), Datum::Int4(2)]
        ),
        Datum::Bytea(Vec::new())
    );
    assert_eq!(
        call(&registry, "substring", &[value.clone(), Datum::Int4(2)]),
        Datum::Bytea(vec![0x34, 0x56])
    );
    assert_eq!(
        call(
            &registry,
            "position",
            &[Datum::Bytea(vec![0x34]), value.clone()]
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "position",
            &[Datum::Bytea(vec![0x99]), value.clone()]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "position",
            &[Datum::Bytea(Vec::new()), value.clone()]
        ),
        Datum::Int4(1)
    );

    let pair = Datum::Bytea(vec![0x12, 0x34]);
    assert_eq!(
        call(&registry, "get_byte", &[pair.clone(), Datum::Int4(1)]),
        Datum::Int4(0x34)
    );
    assert_eq!(
        call_err(&registry, "get_byte", &[pair.clone(), Datum::Int4(5)]).to_string(),
        "index 5 out of valid range, 0..1"
    );
    assert_eq!(
        call(
            &registry,
            "set_byte",
            &[pair.clone(), Datum::Int4(1), Datum::Int4(255)]
        ),
        Datum::Bytea(vec![0x12, 0xff])
    );
    assert_eq!(
        call(
            &registry,
            "set_byte",
            &[pair.clone(), Datum::Int4(1), Datum::Int4(256)]
        ),
        Datum::Bytea(vec![0x12, 0x00])
    );

    let byte = Datum::Bytea(vec![0x12]);
    assert_eq!(
        call(&registry, "get_bit", &[byte.clone(), Datum::Int4(0)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call_err(&registry, "get_bit", &[byte.clone(), Datum::Int4(9)]).to_string(),
        "index 9 out of valid range, 0..7"
    );
    assert_eq!(
        call(
            &registry,
            "set_bit",
            &[byte.clone(), Datum::Int4(3), Datum::Int4(1)]
        ),
        Datum::Bytea(vec![0x1a])
    );
    assert_eq!(
        call_err(
            &registry,
            "set_bit",
            &[byte, Datum::Int4(3), Datum::Int4(2)]
        )
        .to_string(),
        "new bit must be 0 or 1"
    );
    assert_eq!(
        call(&registry, "length", std::slice::from_ref(&pair)),
        Datum::Int4(2)
    );
    assert_eq!(call(&registry, "octet_length", &[pair]), Datum::Int4(2));
    assert_eq!(call(&registry, "getdatabaseencoding", &[]), text("UTF8"));
}

#[test]
fn quote_ident_edge_cases() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "quote_ident", &[text("foo")]), text("foo"));
    assert_eq!(
        call(&registry, "quote_ident", &[text("select")]),
        text("\"select\"")
    );
    assert_eq!(call(&registry, "quote_ident", &[text("")]), text("\"\""));
    assert_eq!(
        call(&registry, "quote_ident", &[text("a b")]),
        text("\"a b\"")
    );
    assert_eq!(
        call(&registry, "quote_ident", &[text("a\"b")]),
        text("\"a\"\"b\"")
    );
}

// ---------------------------------------------------------------------------
// Array functions
// ---------------------------------------------------------------------------

#[test]
fn array_positions_and_dims() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "array_positions",
            &[int_array(&[1, 2, 1, 3]), Datum::Int4(1)]
        ),
        int_array(&[1, 3])
    );
    assert_eq!(
        call(&registry, "array_dims", &[int_array(&[1, 2, 3])]),
        text("[1:3]")
    );
    let nested = Datum::Array(vec![int_array(&[1, 2]), int_array(&[3, 4])]);
    assert_eq!(
        call(&registry, "array_dims", std::slice::from_ref(&nested)),
        text("[1:2][1:2]")
    );
    assert_eq!(
        call(&registry, "array_lower", &[nested.clone(), Datum::Int4(2)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "array_upper", &[nested, Datum::Int4(2)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "array_dims", &[Datum::Array(Vec::new())]),
        Datum::Null
    );
}

#[test]
fn array_shuffle_is_deterministic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "array_shuffle", &[int_array(&[1, 2, 3])]),
        int_array(&[3, 2, 1])
    );
}

#[test]
fn array_sort_orders_and_places_nulls() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "array_sort", &[int_array(&[3, 1, 2])]),
        int_array(&[1, 2, 3])
    );
    assert_eq!(
        call(
            &registry,
            "array_sort",
            &[int_array(&[3, 1, 2]), Datum::Bool(true)]
        ),
        int_array(&[3, 2, 1])
    );
    let with_null = Datum::Array(vec![Datum::Null, Datum::Int4(2), Datum::Int4(1)]);
    assert_eq!(
        call(&registry, "array_sort", std::slice::from_ref(&with_null)),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Null])
    );
    assert_eq!(
        call(
            &registry,
            "array_sort",
            &[with_null, Datum::Bool(false), Datum::Bool(true)]
        ),
        Datum::Array(vec![Datum::Null, Datum::Int4(1), Datum::Int4(2)])
    );
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[test]
fn statistical_aggregates_on_floats() {
    let values = [Datum::Float8(1.0), Datum::Float8(2.0), Datum::Float8(3.0)];
    assert_eq!(
        aggregate_values(AggregateKind::Stddev, &values),
        Datum::Float8(1.0)
    );
    assert_eq!(
        aggregate_values(AggregateKind::Variance, &values),
        Datum::Float8(1.0)
    );
    assert_eq!(
        aggregate_values(AggregateKind::VarPop, &values),
        Datum::Float8(2.0 / 3.0)
    );
    assert_eq!(
        aggregate_values(AggregateKind::StddevPop, &values),
        Datum::Float8((2.0_f64 / 3.0).sqrt())
    );
}

#[test]
fn statistical_aggregates_on_integers_are_numeric() {
    let values = [Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)];
    assert_eq!(
        aggregate_values(AggregateKind::Stddev, &values).to_string(),
        "1.0000000000000000"
    );
}

#[test]
fn correlation_and_covariance() {
    let pairs: [&[Datum]; 3] = [
        &[Datum::Float8(1.0), Datum::Float8(2.0)],
        &[Datum::Float8(2.0), Datum::Float8(4.0)],
        &[Datum::Float8(3.0), Datum::Float8(6.0)],
    ];
    assert_eq!(aggregate(AggregateKind::Corr, &pairs), Datum::Float8(1.0));
    assert_eq!(
        aggregate(AggregateKind::CovarPop, &pairs),
        Datum::Float8(4.0 / 3.0)
    );
    assert_eq!(
        aggregate(AggregateKind::CovarSamp, &pairs),
        Datum::Float8(2.0)
    );
}

#[test]
fn correlation_and_regr_return_null_when_variable_is_constant() {
    let constant_y: [&[Datum]; 3] = [
        &[Datum::Float8(1.0), Datum::Float8(2.0)],
        &[Datum::Float8(1.0), Datum::Float8(4.0)],
        &[Datum::Float8(1.0), Datum::Float8(6.0)],
    ];
    let constant_x: [&[Datum]; 3] = [
        &[Datum::Float8(1.0), Datum::Float8(2.0)],
        &[Datum::Float8(2.0), Datum::Float8(2.0)],
        &[Datum::Float8(3.0), Datum::Float8(2.0)],
    ];

    assert_eq!(aggregate(AggregateKind::Corr, &constant_y), Datum::Null);
    assert_eq!(aggregate(AggregateKind::Corr, &constant_x), Datum::Null);
    assert_eq!(aggregate(AggregateKind::RegrR2, &constant_y), Datum::Null);
    assert_eq!(aggregate(AggregateKind::RegrR2, &constant_x), Datum::Null);
}

#[test]
fn percentile_aggregates() {
    let values = [
        Datum::Int4(1),
        Datum::Int4(2),
        Datum::Int4(3),
        Datum::Int4(4),
    ];
    assert_eq!(
        percentile(AggregateKind::PercentileCont, &values, 0.5),
        Datum::Float8(2.5)
    );
    assert_eq!(
        percentile(AggregateKind::PercentileDisc, &values, 0.5),
        Datum::Int4(2)
    );
    assert_eq!(
        percentile(AggregateKind::PercentileCont, &values, 0.25),
        Datum::Float8(1.75)
    );
    assert_eq!(
        percentile(AggregateKind::PercentileDisc, &values, 0.25),
        Datum::Int4(1)
    );

    let mut state = AggregateState::init(AggregateKind::PercentileCont);
    assert_eq!(
        state.accumulate(&[Datum::Int4(1), Datum::Float8(1.5)]),
        Err(FuncError::InvalidArgument(
            "percentile value 1.5 is not between 0 and 1".into()
        ))
    );
}

#[test]
fn mode_picks_the_most_frequent_value() {
    let values = [
        Datum::Int4(1),
        Datum::Int4(2),
        Datum::Null,
        Datum::Int4(2),
        Datum::Int4(3),
    ];
    assert_eq!(
        aggregate_values(AggregateKind::Mode, &values),
        Datum::Int4(2)
    );
}

#[test]
fn every_and_bitwise_aggregates() {
    assert_eq!(
        aggregate_values(
            AggregateKind::BoolAnd,
            &[Datum::Bool(true), Datum::Bool(true)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        aggregate_values(
            AggregateKind::BoolAnd,
            &[Datum::Bool(true), Datum::Bool(false)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        aggregate_values(AggregateKind::BitAnd, &[Datum::Int4(6), Datum::Int4(3)]),
        Datum::Int4(2)
    );
    assert_eq!(
        aggregate_values(AggregateKind::BitOr, &[Datum::Int4(6), Datum::Int4(3)]),
        Datum::Int4(7)
    );
    assert_eq!(
        aggregate_values(AggregateKind::BitAnd, &[Datum::Int8(6), Datum::Int8(3)]),
        Datum::Int8(2)
    );
}

#[test]
fn json_agg_and_ordered_array_agg() {
    let values = [Datum::Int4(1), Datum::Null, text("x")];
    assert_eq!(
        aggregate_values(AggregateKind::JsonAgg, &values),
        Datum::Json("[1,null,\"x\"]".to_owned())
    );

    // ORDER BY is applied by the caller; the aggregate preserves input order.
    let ordered = [Datum::Int4(3), Datum::Int4(1), Datum::Int4(2)];
    assert_eq!(
        aggregate_values(AggregateKind::ArrayAgg, &ordered),
        int_array(&[3, 1, 2])
    );
}

// ---------------------------------------------------------------------------
// Date/time
// ---------------------------------------------------------------------------

#[test]
fn date_bin_aligns_to_stride() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "date_bin",
            &[
                Datum::Interval(Interval::parse("15 minutes").unwrap()),
                Datum::Timestamp("2000-01-01 01:07:00".parse().unwrap()),
                Datum::Timestamp("2000-01-01 00:00:00".parse().unwrap()),
            ]
        ),
        Datum::Timestamp("2000-01-01 01:00:00".parse().unwrap())
    );
    let month_stride = call_err(
        &registry,
        "date_bin",
        &[
            Datum::Interval(Interval::parse("1 mon").unwrap()),
            Datum::Timestamp("2000-01-01 01:07:00".parse().unwrap()),
            Datum::Timestamp("2000-01-01 00:00:00".parse().unwrap()),
        ],
    );
    assert_eq!(month_stride.sqlstate(), "0A000");
    assert_eq!(
        month_stride.to_string(),
        "timestamps cannot be binned into intervals containing months or years"
    );

    let zero_stride = call_err(
        &registry,
        "date_bin",
        &[
            Datum::Interval(Interval::parse("0 seconds").unwrap()),
            Datum::Timestamp("2000-01-01 01:07:00".parse().unwrap()),
            Datum::Timestamp("2000-01-01 00:00:00".parse().unwrap()),
        ],
    );
    assert_eq!(zero_stride.sqlstate(), "22008");
    assert_eq!(zero_stride.to_string(), "stride must be greater than zero");

    let negative_stride = call_err(
        &registry,
        "date_bin",
        &[
            Datum::Interval(Interval::parse("-5 seconds").unwrap()),
            Datum::Timestamp("2000-01-01 01:07:00".parse().unwrap()),
            Datum::Timestamp("2000-01-01 00:00:00".parse().unwrap()),
        ],
    );
    assert_eq!(negative_stride.sqlstate(), "22008");
    assert_eq!(
        negative_stride.to_string(),
        "stride must be greater than zero"
    );
}

#[test]
fn make_interval_combines_fields() {
    let registry = Registry::bootstrap();
    let interval = call(
        &registry,
        "make_interval",
        &[
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Int4(3),
            Datum::Int4(4),
            Datum::Int4(5),
            Datum::Int4(6),
            Datum::Float8(7.5),
        ],
    );
    assert_eq!(
        interval,
        Datum::Interval(Interval::new(14, 25, 18_367_500_000))
    );
    assert_eq!(interval.to_string(), "1 year 2 mons 25 days 05:06:07.5");
}

#[test]
fn make_interval_defaults_to_zero() {
    let registry = Registry::bootstrap();
    let interval = call(&registry, "make_interval", &[]);
    assert_eq!(interval, Datum::Interval(Interval::new(0, 0, 0)));
    assert_eq!(interval.to_string(), "00:00:00");
}

#[test]
fn justify_functions_normalize_intervals() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "justify_hours",
            &[Datum::Interval(Interval::parse("36 hours").unwrap())]
        )
        .to_string(),
        "1 day 12:00:00"
    );
    assert_eq!(
        call(
            &registry,
            "justify_days",
            &[Datum::Interval(Interval::parse("35 days").unwrap())]
        )
        .to_string(),
        "1 mon 5 days"
    );
    assert_eq!(
        call(
            &registry,
            "justify_interval",
            &[Datum::Interval(Interval::parse("1 day 36 hours").unwrap())]
        )
        .to_string(),
        "2 days 12:00:00"
    );
}

#[test]
fn extract_supports_iso_and_julian_fields() {
    let registry = Registry::bootstrap();
    let value = Datum::Date(rusty_types::datetime::Date::from_ymd(2024, 2, 29).unwrap());
    assert_eq!(
        call(&registry, "extract", &[text("isodow"), value.clone()]).to_string(),
        "4"
    );
    assert_eq!(
        call(&registry, "extract", &[text("week"), value.clone()]).to_string(),
        "9"
    );
    assert_eq!(
        call(&registry, "extract", &[text("epoch"), value.clone()]).to_string(),
        "1709164800"
    );
    assert_eq!(
        call(&registry, "extract", &[text("century"), value.clone()]).to_string(),
        "21"
    );
    assert_eq!(
        call(&registry, "extract", &[text("millennium"), value]).to_string(),
        "3"
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[
                text("julian"),
                Datum::Date(rusty_types::datetime::Date::from_ymd(2000, 1, 1).unwrap())
            ]
        )
        .to_string(),
        "2451545"
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[
                text("julian"),
                Datum::Timestamp("2000-01-01 12:00:00".parse().unwrap())
            ]
        )
        .to_string(),
        "2451545.000000"
    );
}

// ---------------------------------------------------------------------------
// Math
// ---------------------------------------------------------------------------

#[test]
fn gcd_and_lcm() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "gcd", &[Datum::Int4(12), Datum::Int4(18)]),
        Datum::Int4(6)
    );
    assert_eq!(
        call(&registry, "gcd", &[Datum::Int4(-12), Datum::Int4(18)]),
        Datum::Int4(6)
    );
    assert_eq!(
        call(&registry, "gcd", &[Datum::Int8(12), Datum::Int8(18)]),
        Datum::Int8(6)
    );
    assert_eq!(
        call(&registry, "lcm", &[Datum::Int4(4), Datum::Int4(6)]),
        Datum::Int4(12)
    );
}

#[test]
fn factorial_computes_arbitrary_precision() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "factorial", &[Datum::Int4(5)]),
        numeric("120")
    );
    assert_eq!(
        call(&registry, "factorial", &[Datum::Int4(0)]),
        numeric("1")
    );
    let err = call_err(&registry, "factorial", &[Datum::Int4(-1)]);
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "factorial of a negative number is undefined"
    );
}

#[test]
fn div_and_mod_truncate_toward_zero() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "div", &[Datum::Int4(9), Datum::Int4(4)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "div", &[Datum::Int4(-9), Datum::Int4(4)]),
        Datum::Int4(-2)
    );
    assert_eq!(
        call(&registry, "mod", &[Datum::Int4(-9), Datum::Int4(4)]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "mod", &[numeric("10.5"), numeric("3")]).to_string(),
        "1.5"
    );
    assert_eq!(
        call_err(&registry, "div", &[Datum::Int4(1), Datum::Int4(0)]),
        FuncError::DivisionByZero
    );
}

#[test]
fn width_bucket_places_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Float8(5.35),
                Datum::Float8(0.024),
                Datum::Float8(10.06),
                Datum::Int4(5)
            ]
        ),
        Datum::Int4(3)
    );
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Float8(-1.0),
                Datum::Float8(0.0),
                Datum::Float8(10.0),
                Datum::Int4(5)
            ]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Float8(15.0),
                Datum::Float8(0.0),
                Datum::Float8(10.0),
                Datum::Int4(5)
            ]
        ),
        Datum::Int4(6)
    );
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Int4(4),
                Datum::Int4(0),
                Datum::Int4(10),
                Datum::Int4(5)
            ]
        ),
        Datum::Int4(3)
    );
    let err = call_err(
        &registry,
        "width_bucket",
        &[
            Datum::Float8(1.0),
            Datum::Float8(0.0),
            Datum::Float8(10.0),
            Datum::Int4(0),
        ],
    );
    assert!(matches!(err, FuncError::InvalidArgumentForWidthBucket(_)));
    assert_eq!(err.sqlstate(), "2201G");
}

#[test]
fn width_bucket_rejects_nan_infinite_bounds_and_handles_descending() {
    let registry = Registry::bootstrap();

    let nan_err = call_err(
        &registry,
        "width_bucket",
        &[
            Datum::Float8(f64::NAN),
            Datum::Float8(0.0),
            Datum::Float8(10.0),
            Datum::Int4(5),
        ],
    );
    assert!(matches!(
        nan_err,
        FuncError::InvalidArgumentForWidthBucket(_)
    ));
    assert_eq!(nan_err.sqlstate(), "2201G");
    assert_eq!(
        nan_err.to_string(),
        "operand, lower bound, and upper bound cannot be NaN"
    );

    let inf_bound_err = call_err(
        &registry,
        "width_bucket",
        &[
            Datum::Float8(1.0),
            Datum::Float8(f64::NEG_INFINITY),
            Datum::Float8(10.0),
            Datum::Int4(5),
        ],
    );
    assert_eq!(inf_bound_err.sqlstate(), "2201G");
    assert_eq!(
        inf_bound_err.to_string(),
        "lower and upper bounds must be finite"
    );

    let equal_bounds_err = call_err(
        &registry,
        "width_bucket",
        &[
            Datum::Float8(1.0),
            Datum::Float8(5.0),
            Datum::Float8(5.0),
            Datum::Int4(5),
        ],
    );
    assert_eq!(equal_bounds_err.sqlstate(), "2201G");
    assert_eq!(
        equal_bounds_err.to_string(),
        "lower bound cannot equal upper bound"
    );

    // Descending bounds are supported by PostgreSQL.
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Float8(5.0),
                Datum::Float8(10.0),
                Datum::Float8(0.0),
                Datum::Int4(5),
            ]
        ),
        Datum::Int4(3)
    );

    // Infinite operand is allowed when bounds are finite.
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                Datum::Float8(f64::INFINITY),
                Datum::Float8(0.0),
                Datum::Float8(10.0),
                Datum::Int4(5),
            ]
        ),
        Datum::Int4(6)
    );

    let numeric_nan_err = call_err(
        &registry,
        "width_bucket",
        &[numeric("NaN"), numeric("0"), numeric("10"), Datum::Int4(5)],
    );
    assert_eq!(numeric_nan_err.sqlstate(), "2201G");
}

#[test]
fn width_bucket_numeric_uses_numeric_precision() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                numeric("10000000000000001"),
                numeric("0"),
                numeric("10000000000000002"),
                Datum::Int4(2),
            ]
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                numeric("10000000000000001"),
                numeric("0"),
                numeric("10000000000000003"),
                Datum::Int4(3),
            ]
        ),
        Datum::Int4(3)
    );
    assert_eq!(
        call(
            &registry,
            "width_bucket",
            &[
                numeric("5"),
                numeric("10"),
                numeric("0"),
                Datum::Int4(5),
            ]
        ),
        Datum::Int4(3)
    );
}

#[test]
fn degrees_and_radians_convert() {
    let registry = Registry::bootstrap();
    match call(&registry, "degrees", &[Datum::Float8(PI)]) {
        Datum::Float8(value) => assert!((value - 180.0).abs() < 1e-12),
        other => panic!("expected float8, got {other:?}"),
    }
    match call(&registry, "radians", &[Datum::Float8(180.0)]) {
        Datum::Float8(value) => assert!((value - PI).abs() < 1e-12),
        other => panic!("expected float8, got {other:?}"),
    }
}

#[test]
fn null_propagation_for_new_functions() {
    let registry = Registry::bootstrap();
    for (name, args) in [
        ("gcd", vec![Datum::Null, Datum::Int4(1)]),
        ("normalize", vec![Datum::Null]),
        ("array_sort", vec![Datum::Null]),
        ("array_dims", vec![Datum::Null]),
        ("justify_hours", vec![Datum::Null]),
        ("translate", vec![Datum::Null, text("a"), text("b")]),
    ] {
        assert_eq!(call(&registry, name, &args), Datum::Null, "{name}");
    }
}

#[test]
fn bytea_substring_negative_length_reports_substring_sqlstate() {
    let registry = Registry::bootstrap();
    let err = call_err(
        &registry,
        "substring",
        &[Datum::Bytea(b"hello".to_vec()), Datum::Int4(2), Datum::Int4(-1)],
    );
    assert_eq!(err.sqlstate(), "22011");
    assert_eq!(err.to_string(), "negative substring length not allowed");
}

#[test]
fn bytea_get_and_set_byte_out_of_range_report_array_subscript_sqlstate() {
    let registry = Registry::bootstrap();
    let get_err = call_err(&registry, "get_byte", &[Datum::Bytea(vec![0x12, 0x34]), Datum::Int4(4)]);
    assert_eq!(get_err.sqlstate(), "2202E");
    assert_eq!(get_err.to_string(), "index 4 out of valid range, 0..1");

    let set_err = call_err(
        &registry,
        "set_byte",
        &[Datum::Bytea(vec![0x12, 0x34]), Datum::Int4(-1), Datum::Int4(0)],
    );
    assert_eq!(set_err.sqlstate(), "2202E");
    assert_eq!(set_err.to_string(), "index -1 out of valid range, 0..1");
}

#[test]
fn bytea_get_and_set_bit_out_of_range_report_array_subscript_sqlstate() {
    let registry = Registry::bootstrap();
    let get_err = call_err(&registry, "get_bit", &[Datum::Bytea(vec![0x00]), Datum::Int4(8)]);
    assert_eq!(get_err.sqlstate(), "2202E");
    assert_eq!(get_err.to_string(), "index 8 out of valid range, 0..7");

    let set_err = call_err(
        &registry,
        "set_bit",
        &[Datum::Bytea(vec![0x00]), Datum::Int4(8), Datum::Int4(1)],
    );
    assert_eq!(set_err.sqlstate(), "2202E");
    assert_eq!(set_err.to_string(), "index 8 out of valid range, 0..7");
}

#[test]
fn bit_substring_negative_length_reports_substring_sqlstate() {
    let registry = Registry::bootstrap();
    let bit = Datum::Bit("101".parse().unwrap());
    let err = call_err(&registry, "substring", &[bit, Datum::Int4(1), Datum::Int4(-1)]);
    assert_eq!(err.sqlstate(), "22011");
    assert_eq!(err.to_string(), "negative substring length not allowed");
}

#[test]
fn bit_overlay_replaces_spans_and_accepts_negative_length() {
    let registry = Registry::bootstrap();
    let bit = |value: &str| Datum::Bit(value.parse().unwrap());
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[
                bit("10101010"),
                bit("111"),
                Datum::Int4(2),
                Datum::Int4(3)
            ]
        ),
        bit("11111010")
    );
    // Negative length shifts the suffix to the start, retaining the source.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[
                bit("10101010"),
                bit("111"),
                Datum::Int4(2),
                Datum::Int4(-1)
            ]
        ),
        bit("111110101010")
    );
    // Start past the end appends the replacement.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[
                bit("10101010"),
                bit("111"),
                Datum::Int4(9),
                Datum::Int4(2)
            ]
        ),
        bit("10101010111")
    );
}

#[test]
fn bit_overlay_non_positive_start_reports_substring_sqlstate() {
    let registry = Registry::bootstrap();
    for start in [0, -2, i32::MIN] {
        let err = call_err(
            &registry,
            "overlay",
            &[
                Datum::Bit("101".parse().unwrap()),
                Datum::Bit("0".parse().unwrap()),
                Datum::Int4(start),
                Datum::Int4(3),
            ],
        );
        assert_eq!(err.sqlstate(), "22011", "start {start}");
        assert_eq!(
            err.to_string(),
            "negative substring length not allowed",
            "start {start}"
        );
    }
    let overflow = call_err(
        &registry,
        "overlay",
        &[
            Datum::Bit("101".parse().unwrap()),
            Datum::Bit("0".parse().unwrap()),
            Datum::Int4(i32::MAX),
            Datum::Int4(1),
        ],
    );
    assert_eq!(overflow.sqlstate(), "22003");
    assert_eq!(overflow.to_string(), "integer out of range");
}
