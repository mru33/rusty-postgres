//! Integration tests for degree-based trigonometry, special math functions,
//! numeric scale helpers, base conversion, CRC checksums and UUID functions.

use std::f64::consts::{E, PI};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_funcs::{FuncError, Registry};
use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::uuid::Uuid;

/// Builds a numeric datum from a decimal string.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().expect("valid numeric"))
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry
        .call(name, args)
        .expect_err(&format!("{name}({args:?}) should fail"))
}

/// Returns the `float8` value of a call.
fn call_float8(registry: &Registry, name: &str, args: &[Datum]) -> f64 {
    match call(registry, name, args) {
        Datum::Float8(value) => value,
        other => panic!("{name}({args:?}) returned {other:?}, expected float8"),
    }
}

/// Returns the `text` value of a call.
fn call_text(registry: &Registry, name: &str, args: &[Datum]) -> String {
    match call(registry, name, args) {
        Datum::Text(value) => value,
        other => panic!("{name}({args:?}) returned {other:?}, expected text"),
    }
}

/// Returns the `numeric` value of a call.
fn call_numeric(registry: &Registry, name: &str, args: &[Datum]) -> Numeric {
    match call(registry, name, args) {
        Datum::Numeric(value) => value,
        other => panic!("{name}({args:?}) returned {other:?}, expected numeric"),
    }
}

/// Asserts two floating-point values are equal within an absolute tolerance.
fn assert_close(actual: f64, expected: f64, label: &str) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{label}: {actual} != {expected}"
    );
}

/// Asserts two floating-point values are relatively close.
fn assert_relative_close(actual: f64, expected: f64, label: &str) {
    let tolerance = expected.abs().max(1.0) * 1e-12;
    assert!(
        (actual - expected).abs() < tolerance,
        "{label}: {actual} != {expected}"
    );
}

#[test]
fn degree_trigonometric_functions() {
    let registry = Registry::bootstrap();

    assert_close(
        call_float8(&registry, "sind", &[Datum::Float8(0.0)]),
        0.0,
        "sind(0)",
    );
    assert_close(
        call_float8(&registry, "sind", &[Datum::Float8(30.0)]),
        0.5,
        "sind(30)",
    );
    assert_eq!(call_float8(&registry, "sind", &[Datum::Float8(90.0)]), 1.0);
    assert_close(
        call_float8(&registry, "sind", &[Datum::Float8(180.0)]),
        0.0,
        "sind(180)",
    );
    assert_eq!(
        call_float8(&registry, "sind", &[Datum::Float8(270.0)]),
        -1.0
    );
    assert_close(
        call_float8(&registry, "sind", &[Datum::Float8(-30.0)]),
        -0.5,
        "sind(-30)",
    );

    assert_eq!(call_float8(&registry, "cosd", &[Datum::Float8(0.0)]), 1.0);
    assert_eq!(call_float8(&registry, "cosd", &[Datum::Float8(90.0)]), 0.0);
    assert_close(
        call_float8(&registry, "cosd", &[Datum::Float8(60.0)]),
        0.5,
        "cosd(60)",
    );
    assert_eq!(
        call_float8(&registry, "cosd", &[Datum::Float8(180.0)]),
        -1.0
    );
    assert_eq!(call_float8(&registry, "cosd", &[Datum::Float8(270.0)]), 0.0);

    assert_close(
        call_float8(&registry, "tand", &[Datum::Float8(0.0)]),
        0.0,
        "tand(0)",
    );
    assert_close(
        call_float8(&registry, "tand", &[Datum::Float8(45.0)]),
        1.0,
        "tand(45)",
    );
    assert_close(
        call_float8(&registry, "tand", &[Datum::Float8(135.0)]),
        -1.0,
        "tand(135)",
    );
    assert!(call_float8(&registry, "tand", &[Datum::Float8(90.0)]).is_infinite());

    assert_close(
        call_float8(&registry, "cotd", &[Datum::Float8(45.0)]),
        1.0,
        "cotd(45)",
    );
    assert_eq!(call_float8(&registry, "cotd", &[Datum::Float8(90.0)]), 0.0);
    assert!(call_float8(&registry, "cotd", &[Datum::Float8(0.0)]).is_infinite());

    assert_close(
        call_float8(&registry, "cot", &[Datum::Float8(PI / 4.0)]),
        1.0,
        "cot(pi/4)",
    );
    assert!(call_float8(&registry, "cot", &[Datum::Float8(0.0)]).is_infinite());

    assert_close(
        call_float8(&registry, "asind", &[Datum::Float8(0.5)]),
        30.0,
        "asind(0.5)",
    );
    assert_eq!(call_float8(&registry, "asind", &[Datum::Float8(1.0)]), 90.0);
    assert_eq!(
        call_float8(&registry, "asind", &[Datum::Float8(-1.0)]),
        -90.0
    );
    assert_close(
        call_float8(&registry, "acosd", &[Datum::Float8(0.5)]),
        60.0,
        "acosd(0.5)",
    );
    assert_eq!(call_float8(&registry, "acosd", &[Datum::Float8(1.0)]), 0.0);
    assert_eq!(
        call_float8(&registry, "acosd", &[Datum::Float8(-1.0)]),
        180.0
    );
    assert_close(
        call_float8(&registry, "acosd", &[Datum::Float8(-0.5)]),
        120.0,
        "acosd(-0.5)",
    );
    assert_close(
        call_float8(&registry, "atand", &[Datum::Float8(1.0)]),
        45.0,
        "atand(1)",
    );
    assert_close(
        call_float8(&registry, "atand", &[Datum::Float8(f64::INFINITY)]),
        90.0,
        "atand(inf)",
    );
    assert_close(
        call_float8(
            &registry,
            "atan2d",
            &[Datum::Float8(1.0), Datum::Float8(1.0)],
        ),
        45.0,
        "atan2d(1, 1)",
    );
    assert_close(
        call_float8(
            &registry,
            "atan2d",
            &[Datum::Float8(0.0), Datum::Float8(-1.0)],
        ),
        180.0,
        "atan2d(0, -1)",
    );
    assert_close(
        call_float8(
            &registry,
            "atan2d",
            &[Datum::Float8(-1.0), Datum::Float8(0.0)],
        ),
        -90.0,
        "atan2d(-1, 0)",
    );

    // NaN propagates and infinities are rejected.
    assert!(call_float8(&registry, "sind", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "cosd", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "tand", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "cotd", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "cot", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "asind", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "acosd", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(call_float8(&registry, "atand", &[Datum::Float8(f64::NAN)]).is_nan());
    assert!(
        call_float8(
            &registry,
            "atan2d",
            &[Datum::Float8(f64::NAN), Datum::Float8(1.0)]
        )
        .is_nan()
    );
    for name in ["sind", "cosd", "tand", "cotd", "cot"] {
        let error = call_err(&registry, name, &[Datum::Float8(f64::INFINITY)]);
        assert_eq!(error.sqlstate(), "22003", "{name}");
        assert_eq!(error.to_string(), "input is out of range", "{name}");
    }

    for (name, value) in [
        ("asind", 2.0),
        ("asind", -1.5),
        ("acosd", 2.0),
        ("acosd", -1.5),
    ] {
        let error = call_err(&registry, name, &[Datum::Float8(value)]);
        assert_eq!(error.sqlstate(), "22003", "{name}({value})");
        assert_eq!(
            error.to_string(),
            "input is out of range",
            "{name}({value})"
        );
    }
}

#[test]
fn error_and_gamma_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(call_float8(&registry, "erf", &[Datum::Float8(0.0)]), 0.0);
    assert_close(
        call_float8(&registry, "erf", &[Datum::Float8(0.5)]),
        0.520_499_877_813_046_5,
        "erf(0.5)",
    );
    assert_close(
        call_float8(&registry, "erf", &[Datum::Float8(1.0)]),
        0.842_700_792_949_714_9,
        "erf(1)",
    );
    assert_close(
        call_float8(&registry, "erf", &[Datum::Float8(-1.0)]),
        -0.842_700_792_949_714_9,
        "erf(-1)",
    );
    assert_close(
        call_float8(&registry, "erf", &[Datum::Float8(2.0)]),
        0.995_322_265_018_952_7,
        "erf(2)",
    );
    assert_eq!(
        call_float8(&registry, "erf", &[Datum::Float8(f64::INFINITY)]),
        1.0
    );
    assert_eq!(
        call_float8(&registry, "erf", &[Datum::Float8(f64::NEG_INFINITY)]),
        -1.0
    );
    assert!(call_float8(&registry, "erf", &[Datum::Float8(f64::NAN)]).is_nan());

    assert_eq!(call_float8(&registry, "erfc", &[Datum::Float8(0.0)]), 1.0);
    assert_close(
        call_float8(&registry, "erfc", &[Datum::Float8(1.0)]),
        0.157_299_207_050_285_13,
        "erfc(1)",
    );
    assert_close(
        call_float8(&registry, "erfc", &[Datum::Float8(2.0)]),
        0.004_677_734_981_047_266,
        "erfc(2)",
    );
    assert_relative_close(
        call_float8(&registry, "erfc", &[Datum::Float8(10.0)]),
        2.088_487_583_762_545e-45,
        "erfc(10)",
    );
    assert_close(
        call_float8(&registry, "erfc", &[Datum::Float8(-1.0)]),
        1.842_700_792_949_714_8,
        "erfc(-1)",
    );
    assert_eq!(
        call_float8(&registry, "erfc", &[Datum::Float8(f64::INFINITY)]),
        0.0
    );
    assert_eq!(
        call_float8(&registry, "erfc", &[Datum::Float8(f64::NEG_INFINITY)]),
        2.0
    );
    assert!(call_float8(&registry, "erfc", &[Datum::Float8(f64::NAN)]).is_nan());

    assert_close(
        call_float8(&registry, "gamma", &[Datum::Float8(1.0)]),
        1.0,
        "gamma(1)",
    );
    assert_close(
        call_float8(&registry, "gamma", &[Datum::Float8(5.0)]),
        24.0,
        "gamma(5)",
    );
    assert_close(
        call_float8(&registry, "gamma", &[Datum::Float8(0.5)]),
        PI.sqrt(),
        "gamma(0.5)",
    );
    assert_close(
        call_float8(&registry, "gamma", &[Datum::Float8(-0.5)]),
        -2.0 * PI.sqrt(),
        "gamma(-0.5)",
    );
    assert_close(
        call_float8(&registry, "gamma", &[Datum::Float8(1.5)]),
        0.5 * PI.sqrt(),
        "gamma(1.5)",
    );
    assert_relative_close(
        call_float8(&registry, "gamma", &[Datum::Float8(10.0)]),
        362_880.0,
        "gamma(10)",
    );
    assert_eq!(
        call_float8(&registry, "gamma", &[Datum::Float8(f64::INFINITY)]),
        f64::INFINITY
    );
    assert!(call_float8(&registry, "gamma", &[Datum::Float8(f64::NAN)]).is_nan());
    for value in [0.0, -0.0, -1.0, -2.0, 172.0, f64::NEG_INFINITY] {
        let error = call_err(&registry, "gamma", &[Datum::Float8(value)]);
        assert_eq!(error.sqlstate(), "22003", "gamma({value})");
        assert!(
            error.to_string().contains("out of range"),
            "gamma({value}): {error}"
        );
    }

    assert_eq!(call_float8(&registry, "lgamma", &[Datum::Float8(1.0)]), 0.0);
    assert_eq!(call_float8(&registry, "lgamma", &[Datum::Float8(2.0)]), 0.0);
    assert_close(
        call_float8(&registry, "lgamma", &[Datum::Float8(0.5)]),
        PI.sqrt().ln(),
        "lgamma(0.5)",
    );
    assert_close(
        call_float8(&registry, "lgamma", &[Datum::Float8(5.0)]),
        24.0_f64.ln(),
        "lgamma(5)",
    );
    assert_close(
        call_float8(&registry, "lgamma", &[Datum::Float8(-0.5)]),
        (2.0 * PI.sqrt()).ln(),
        "lgamma(-0.5)",
    );
    assert_eq!(
        call_float8(&registry, "lgamma", &[Datum::Float8(f64::INFINITY)]),
        f64::INFINITY
    );
    assert_eq!(
        call_float8(&registry, "lgamma", &[Datum::Float8(f64::NEG_INFINITY)]),
        f64::INFINITY
    );
    assert!(call_float8(&registry, "lgamma", &[Datum::Float8(f64::NAN)]).is_nan());
    for value in [0.0, -1.0, -3.0] {
        let error = call_err(&registry, "lgamma", &[Datum::Float8(value)]);
        assert_eq!(error.sqlstate(), "22003", "lgamma({value})");
        assert!(
            error.to_string().contains("out of range"),
            "lgamma({value}): {error}"
        );
    }
}

#[test]
fn numeric_scale_helpers() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "min_scale", &[numeric("1.2300")]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "min_scale", &[numeric("100")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "min_scale", &[numeric("100.00")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "min_scale", &[numeric("0.00100")]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "min_scale", &[numeric("-1.2300")]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "min_scale", &[numeric("0.000")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "min_scale", &[Datum::Numeric(Numeric::nan())]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "min_scale",
            &[Datum::Numeric(Numeric::infinity())]
        ),
        Datum::Null
    );

    let trimmed = call_numeric(&registry, "trim_scale", &[numeric("1.2300")]);
    assert_eq!(trimmed.to_string(), "1.23");
    assert_eq!(trimmed.dscale(), 2);

    let trimmed = call_numeric(&registry, "trim_scale", &[numeric("100.00")]);
    assert_eq!(trimmed.to_string(), "100");
    assert_eq!(trimmed.dscale(), 0);

    let trimmed = call_numeric(&registry, "trim_scale", &[numeric("0.00100")]);
    assert_eq!(trimmed.to_string(), "0.001");
    assert_eq!(trimmed.dscale(), 3);

    let trimmed = call_numeric(&registry, "trim_scale", &[numeric("100")]);
    assert_eq!(trimmed.to_string(), "100");
    assert_eq!(trimmed.dscale(), 0);

    assert!(call_numeric(&registry, "trim_scale", &[Datum::Numeric(Numeric::nan())]).is_nan());
    assert_eq!(
        call_numeric(
            &registry,
            "trim_scale",
            &[Datum::Numeric(Numeric::infinity())]
        ),
        Numeric::infinity()
    );
}

#[test]
fn base_conversion_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(call_text(&registry, "to_bin", &[Datum::Int4(5)]), "101");
    assert_eq!(call_text(&registry, "to_bin", &[Datum::Int4(0)]), "0");
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int4(255)]),
        "11111111"
    );
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int4(-1)]),
        "11111111111111111111111111111111"
    );
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int4(-8)]),
        "11111111111111111111111111111000"
    );

    assert_eq!(call_text(&registry, "to_bin", &[Datum::Int8(5)]), "101");
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int8(-1)]),
        "1111111111111111111111111111111111111111111111111111111111111111"
    );
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int8(i64::MIN)]),
        "1000000000000000000000000000000000000000000000000000000000000000"
    );
    assert_eq!(
        call_text(&registry, "to_bin", &[Datum::Int8(i64::MAX)]),
        "111111111111111111111111111111111111111111111111111111111111111"
    );

    assert_eq!(call_text(&registry, "to_oct", &[Datum::Int4(8)]), "10");
    assert_eq!(call_text(&registry, "to_oct", &[Datum::Int4(0)]), "0");
    assert_eq!(
        call_text(&registry, "to_oct", &[Datum::Int4(-1)]),
        "37777777777"
    );
    assert_eq!(
        call_text(&registry, "to_oct", &[Datum::Int4(-8)]),
        "37777777770"
    );

    assert_eq!(call_text(&registry, "to_oct", &[Datum::Int8(64)]), "100");
    assert_eq!(
        call_text(&registry, "to_oct", &[Datum::Int8(-1)]),
        "1777777777777777777777"
    );
    assert_eq!(
        call_text(&registry, "to_oct", &[Datum::Int8(i64::MIN)]),
        "1000000000000000000000"
    );
}

#[test]
fn crc_checksums() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "crc32", &[Datum::Bytea(b"123456789".to_vec())]),
        Datum::Int8(3_421_780_262)
    );
    assert_eq!(
        call(
            &registry,
            "crc32",
            &[Datum::Bytea(
                b"The quick brown fox jumps over the lazy dog".to_vec()
            )]
        ),
        Datum::Int8(1_095_738_169)
    );
    assert_eq!(
        call(&registry, "crc32", &[Datum::Bytea(Vec::new())]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "crc32", &[Datum::Bytea(b"hello".to_vec())]),
        Datum::Int8(907_060_870)
    );

    assert_eq!(
        call(&registry, "crc32c", &[Datum::Bytea(b"123456789".to_vec())]),
        Datum::Int8(3_808_858_755)
    );
    assert_eq!(
        call(&registry, "crc32c", &[Datum::Bytea(Vec::new())]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "crc32c", &[Datum::Bytea(vec![0x00, 0xff, 0x01])]),
        Datum::Int8(837_551_354)
    );
    assert_eq!(
        call(
            &registry,
            "crc32c",
            &[Datum::Bytea(
                b"The quick brown fox jumps over the lazy dog".to_vec()
            )]
        ),
        Datum::Int8(576_848_900)
    );
}

#[test]
fn uuid_functions() {
    let registry = Registry::bootstrap();

    let uuidv4 = match call(&registry, "uuidv4", &[]) {
        Datum::Uuid(value) => value,
        other => panic!("uuidv4 returned {other:?}"),
    };
    assert_eq!(uuidv4.version(), 4);
    assert_eq!(uuidv4.variant(), 2);

    let uuidv7 = match call(&registry, "uuidv7", &[]) {
        Datum::Uuid(value) => value,
        other => panic!("uuidv7 returned {other:?}"),
    };
    assert_eq!(uuidv7.version(), 7);
    assert_eq!(uuidv7.variant(), 2);
    let extracted = call(&registry, "uuid_extract_timestamp", &[Datum::Uuid(uuidv7)]);
    let extracted_micros = match extracted {
        Datum::TimestampTz(value) => value.micros(),
        other => panic!("uuid_extract_timestamp returned {other:?}"),
    };
    let now_unix_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_micros() as i64;
    let now_pg_micros = now_unix_micros - 946_684_800_000_000;
    assert!(
        (extracted_micros - now_pg_micros).abs() < 5_000_000,
        "{extracted_micros} not close to {now_pg_micros}"
    );

    // A deterministic version 7 UUID with Unix milliseconds 1700000000000.
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&1_700_000_000_000_u64.to_be_bytes()[2..]);
    bytes[6] = 0x7a;
    bytes[8] = 0x8b;
    let known_v7 = Uuid::from_bytes(bytes);
    assert_eq!(
        call(&registry, "uuid_extract_version", &[Datum::Uuid(known_v7)]),
        Datum::Int2(7)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_extract_timestamp",
            &[Datum::Uuid(known_v7)]
        ),
        Datum::TimestampTz(TimestampTz::from_micros(753_315_200_000_000))
    );

    // A deterministic version 1 UUID with the 60-bit timestamp zero.
    let mut v1_bytes = [0u8; 16];
    v1_bytes[6] = 0x10;
    v1_bytes[8] = 0x80;
    let known_v1 = Uuid::from_bytes(v1_bytes);
    assert_eq!(
        call(&registry, "uuid_extract_version", &[Datum::Uuid(known_v1)]),
        Datum::Int2(1)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_extract_timestamp",
            &[Datum::Uuid(known_v1)]
        ),
        Datum::TimestampTz(TimestampTz::from_micros(-13_165_977_600_000_000))
    );

    // Version 4 UUIDs carry no timestamp.
    assert_eq!(
        call(&registry, "uuid_extract_timestamp", &[Datum::Uuid(uuidv4)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "uuid_extract_version", &[Datum::Uuid(uuidv4)]),
        Datum::Int2(4)
    );

    // Non-RFC 9562 variant bits produce NULL.
    assert_eq!(
        call(&registry, "uuid_extract_version", &[Datum::Uuid(Uuid::NIL)]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "uuid_extract_timestamp",
            &[Datum::Uuid(Uuid::NIL)]
        ),
        Datum::Null
    );

    // A valid variant with an arbitrary version nibble reports it verbatim.
    let mut version8 = [0u8; 16];
    version8[6] = 0x80;
    version8[8] = 0x80;
    let known_v8 = Uuid::from_bytes(version8);
    assert_eq!(
        call(&registry, "uuid_extract_version", &[Datum::Uuid(known_v8)]),
        Datum::Int2(8)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_extract_timestamp",
            &[Datum::Uuid(known_v8)]
        ),
        Datum::Null
    );
}

#[test]
fn deprecated_float8_aliases() {
    let registry = Registry::bootstrap();

    for (alias, canonical, value) in [
        ("dcbrt", "cbrt", 27.0),
        ("dexp", "exp", 1.0),
        ("dlog1", "ln", E),
        ("dlog10", "log10", 100.0),
        ("dround", "round", 2.5),
        ("dsqrt", "sqrt", 81.0),
        ("dtrunc", "trunc", -2.7),
    ] {
        let actual = call_float8(&registry, alias, &[Datum::Float8(value)]);
        let expected = call_float8(&registry, canonical, &[Datum::Float8(value)]);
        assert_eq!(actual.to_bits(), expected.to_bits(), "{alias}({value})");
    }

    assert_close(
        call_float8(&registry, "dcbrt", &[Datum::Float8(27.0)]),
        3.0,
        "dcbrt(27)",
    );
    assert_close(
        call_float8(&registry, "dexp", &[Datum::Float8(1.0)]),
        E,
        "dexp(1)",
    );
    assert_close(
        call_float8(&registry, "dlog1", &[Datum::Float8(E)]),
        1.0,
        "dlog1(e)",
    );
    assert_close(
        call_float8(&registry, "dlog10", &[Datum::Float8(100.0)]),
        2.0,
        "dlog10(100)",
    );
    assert_close(
        call_float8(
            &registry,
            "dpow",
            &[Datum::Float8(2.0), Datum::Float8(10.0)],
        ),
        1024.0,
        "dpow(2, 10)",
    );
    assert_eq!(call_float8(&registry, "dround", &[Datum::Float8(2.5)]), 2.0);
    assert_close(
        call_float8(&registry, "dsqrt", &[Datum::Float8(81.0)]),
        9.0,
        "dsqrt(81)",
    );
    assert_eq!(
        call_float8(&registry, "dtrunc", &[Datum::Float8(-2.7)]),
        -2.0
    );

    assert_eq!(
        call_err(&registry, "dsqrt", &[Datum::Float8(-1.0)]).sqlstate(),
        "2201F"
    );
    assert_eq!(
        call_err(&registry, "dlog1", &[Datum::Float8(0.0)]).sqlstate(),
        "2201E"
    );
    assert_eq!(
        call_err(&registry, "dexp", &[Datum::Float8(1000.0)]).sqlstate(),
        "22003"
    );
    assert_eq!(
        call_err(
            &registry,
            "dpow",
            &[Datum::Float8(0.0), Datum::Float8(-1.0)]
        )
        .sqlstate(),
        "2201F"
    );
}
