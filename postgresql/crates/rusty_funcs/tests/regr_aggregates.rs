//! Integration tests for the `regr_*` regression aggregates.

use rusty_funcs::{AggregateKind, AggregateState, Registry};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_FLOAT8, OID_INT8};

const REGR_FLOAT_KINDS: [(&str, AggregateKind); 9] = [
    ("regr_count", AggregateKind::RegrCount),
    ("regr_avgx", AggregateKind::RegrAvgx),
    ("regr_avgy", AggregateKind::RegrAvgy),
    ("regr_sxx", AggregateKind::RegrSxx),
    ("regr_syy", AggregateKind::RegrSyy),
    ("regr_sxy", AggregateKind::RegrSxy),
    ("regr_slope", AggregateKind::RegrSlope),
    ("regr_intercept", AggregateKind::RegrIntercept),
    ("regr_r2", AggregateKind::RegrR2),
];

/// Runs a two-argument regression aggregate over rows.
fn aggregate(kind: AggregateKind, rows: &[&[Datum]]) -> Datum {
    let mut state = AggregateState::init(kind);
    for row in rows {
        state.accumulate(row).unwrap();
    }
    state.finalize().unwrap()
}

/// Unwraps a float8 result.
fn float8(datum: Datum) -> f64 {
    match datum {
        Datum::Float8(value) => value,
        other => panic!("expected float8, got {other:?}"),
    }
}

#[test]
fn perfect_linear_fit() {
    let rows: [&[Datum]; 3] = [
        &[Datum::Float8(1.0), Datum::Float8(1.0)],
        &[Datum::Float8(2.0), Datum::Float8(2.0)],
        &[Datum::Float8(3.0), Datum::Float8(3.0)],
    ];
    assert_eq!(
        aggregate(AggregateKind::RegrCount, &rows),
        Datum::Int8(3)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrAvgx, &rows),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrAvgy, &rows),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSxx, &rows),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSyy, &rows),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSxy, &rows),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSlope, &rows),
        Datum::Float8(1.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrIntercept, &rows),
        Datum::Float8(0.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrR2, &rows),
        Datum::Float8(1.0)
    );
}

#[test]
fn non_perfect_line() {
    let rows: [&[Datum]; 3] = [
        &[Datum::Float8(1.0), Datum::Float8(1.0)],
        &[Datum::Float8(2.0), Datum::Float8(2.0)],
        &[Datum::Float8(4.0), Datum::Float8(3.0)],
    ];
    assert_eq!(
        aggregate(AggregateKind::RegrCount, &rows),
        Datum::Int8(3)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrAvgx, &rows),
        Datum::Float8(2.0)
    );
    assert!((float8(aggregate(AggregateKind::RegrAvgy, &rows)) - 7.0 / 3.0).abs() < 1e-12);
    assert_eq!(
        aggregate(AggregateKind::RegrSxx, &rows),
        Datum::Float8(2.0)
    );
    assert!((float8(aggregate(AggregateKind::RegrSyy, &rows)) - 14.0 / 3.0).abs() < 1e-12);
    assert_eq!(
        aggregate(AggregateKind::RegrSxy, &rows),
        Datum::Float8(3.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSlope, &rows),
        Datum::Float8(1.5)
    );
    assert!(
        (float8(aggregate(AggregateKind::RegrIntercept, &rows)) - (-2.0 / 3.0)).abs() < 1e-12
    );
    assert!((float8(aggregate(AggregateKind::RegrR2, &rows)) - 27.0 / 28.0).abs() < 1e-12);
}

#[test]
fn nulls_are_skipped() {
    let rows: [&[Datum]; 6] = [
        &[Datum::Float8(1.0), Datum::Float8(1.0)],
        &[Datum::Null, Datum::Float8(2.0)],
        &[Datum::Float8(2.0), Datum::Null],
        &[Datum::Null, Datum::Null],
        &[Datum::Float8(2.0), Datum::Float8(2.0)],
        &[Datum::Float8(3.0), Datum::Float8(3.0)],
    ];
    assert_eq!(
        aggregate(AggregateKind::RegrCount, &rows),
        Datum::Int8(3)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSlope, &rows),
        Datum::Float8(1.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrIntercept, &rows),
        Datum::Float8(0.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrR2, &rows),
        Datum::Float8(1.0)
    );
}

#[test]
fn empty_and_single_row_semantics() {
    let empty: [&[Datum]; 0] = [];
    assert_eq!(
        aggregate(AggregateKind::RegrCount, &empty),
        Datum::Int8(0)
    );
    for (_, kind) in REGR_FLOAT_KINDS.iter().skip(1) {
        assert_eq!(aggregate(*kind, &empty), Datum::Null);
    }

    let single: [&[Datum]; 1] = [&[Datum::Float8(5.0), Datum::Float8(2.0)]];
    assert_eq!(
        aggregate(AggregateKind::RegrCount, &single),
        Datum::Int8(1)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrAvgx, &single),
        Datum::Float8(2.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrAvgy, &single),
        Datum::Float8(5.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSxx, &single),
        Datum::Float8(0.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSyy, &single),
        Datum::Float8(0.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrSxy, &single),
        Datum::Float8(0.0)
    );
    assert_eq!(aggregate(AggregateKind::RegrSlope, &single), Datum::Null);
    assert_eq!(
        aggregate(AggregateKind::RegrIntercept, &single),
        Datum::Null
    );
    assert_eq!(aggregate(AggregateKind::RegrR2, &single), Datum::Null);
}

#[test]
fn horizontal_line_has_null_correlation_and_r2() {
    let rows: [&[Datum]; 2] = [
        &[Datum::Float8(3.0), Datum::Float8(1.0)],
        &[Datum::Float8(3.0), Datum::Float8(2.0)],
    ];
    // y is constant: slope is 0 and intercept is y, but correlation is
    // undefined in PostgreSQL because there is no variation in y.
    assert_eq!(
        aggregate(AggregateKind::RegrSlope, &rows),
        Datum::Float8(0.0)
    );
    assert_eq!(
        aggregate(AggregateKind::RegrIntercept, &rows),
        Datum::Float8(3.0)
    );
    assert_eq!(aggregate(AggregateKind::RegrR2, &rows), Datum::Null);
}

#[test]
fn registry_signatures() {
    let registry = Registry::bootstrap();
    for (name, _) in REGR_FLOAT_KINDS {
        let definition = registry
            .lookup(name, &[OID_FLOAT8, OID_FLOAT8])
            .unwrap_or_else(|error| panic!("{name} should be registered: {error}"));
        let expected = if name == "regr_count" {
            OID_INT8
        } else {
            OID_FLOAT8
        };
        assert_eq!(definition.ret, expected, "{name} return type");
        assert_eq!(definition.args, vec![OID_FLOAT8, OID_FLOAT8]);
    }
}
