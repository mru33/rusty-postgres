//! Integration tests for the Rusty PostgreSQL foundation types.

use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::error::TypeError;
use rusty_types::numeric::Numeric;
use rusty_types::oid;

#[test]
fn numeric_parses_integer() {
    let value: Numeric = "42".parse().unwrap();
    assert_eq!(value.coefficient(), 42);
    assert_eq!(value.scale(), 0);
    assert_eq!(value.to_string(), "42");
}

#[test]
fn numeric_parses_fraction_and_preserves_scale() {
    let value: Numeric = "001.500".parse().unwrap();
    assert_eq!(value.coefficient(), 1500);
    assert_eq!(value.scale(), 3);
    assert_eq!(value.to_string(), "1.500");
}

#[test]
fn numeric_parses_positive_exponent() {
    let value: Numeric = "1.5e3".parse().unwrap();
    assert_eq!(value.to_string(), "1500");
}

#[test]
fn numeric_parses_negative_exponent() {
    let value: Numeric = "1.5e-3".parse().unwrap();
    assert_eq!(value.to_string(), "0.0015");
}

#[test]
fn numeric_parses_negative() {
    let value: Numeric = "-12.34".parse().unwrap();
    assert_eq!(value.to_string(), "-12.34");
    assert_eq!(value.signum(), -1);
}

#[test]
fn numeric_zero_keeps_scale() {
    let value: Numeric = "-0.00".parse().unwrap();
    assert!(value.is_zero());
    assert_eq!(value.to_string(), "0.00");
}

#[test]
fn numeric_add_aligns_scales() {
    let left: Numeric = "1.5".parse().unwrap();
    let right: Numeric = "2.25".parse().unwrap();
    assert_eq!(left.checked_add(&right).unwrap().to_string(), "3.75");
}

#[test]
fn numeric_sub_aligns_scales() {
    let left: Numeric = "1.5".parse().unwrap();
    let right: Numeric = "2.25".parse().unwrap();
    assert_eq!(left.checked_sub(&right).unwrap().to_string(), "-0.75");
}

#[test]
fn numeric_mul_adds_scales() {
    let left: Numeric = "1.5".parse().unwrap();
    let right: Numeric = "2.00".parse().unwrap();
    assert_eq!(left.checked_mul(&right).unwrap().to_string(), "3.000");
}

#[test]
fn numeric_negation() {
    let value: Numeric = "12.30".parse().unwrap();
    let negated = value.checked_neg().unwrap();
    assert_eq!(negated.to_string(), "-12.30");
    assert_eq!(negated.checked_neg().unwrap(), value);
}

#[test]
fn numeric_comparison_ignores_scale() {
    let left: Numeric = "1.0".parse().unwrap();
    let right: Numeric = "1.00".parse().unwrap();
    assert_eq!(left, right);
    assert_eq!(left.cmp(&right), std::cmp::Ordering::Equal);
}

#[test]
fn numeric_ordering() {
    let small: Numeric = "0.09".parse().unwrap();
    let large: Numeric = "0.1".parse().unwrap();
    assert!(small < large);
    let negative: Numeric = "-5".parse().unwrap();
    assert!(negative < small);
}

#[test]
fn numeric_parse_overflow() {
    assert!("1e200000".parse::<Numeric>().is_err());
}

#[test]
fn numeric_mul_overflow() {
    let value: Numeric = "1e131068".parse().unwrap();
    assert!(value.checked_mul(&value).is_err());
}

#[test]
fn numeric_rejects_garbage() {
    assert!(matches!(
        "12x".parse::<Numeric>(),
        Err(TypeError::InvalidInput(_))
    ));
    assert!(matches!(
        "".parse::<Numeric>(),
        Err(TypeError::InvalidInput(_))
    ));
    assert!(matches!(
        "1e".parse::<Numeric>(),
        Err(TypeError::InvalidInput(_))
    ));
}

#[test]
fn numeric_rejects_huge_scale() {
    assert!(matches!(
        "1e-40000".parse::<Numeric>(),
        Err(TypeError::Scale(_))
    ));
}

#[test]
fn date_known_epochs() {
    assert_eq!(Date::UNIX_EPOCH.days(), -10957);
    assert_eq!(Date::POSTGRES_EPOCH.days(), 0);
    assert_eq!(
        Date::from_ymd(1970, 1, 1).unwrap().days_since_unix_epoch(),
        0
    );
    assert_eq!(Date::from_ymd(2000, 1, 1).unwrap().days(), 0);
    assert_eq!(Date::from_ymd(1969, 12, 31).unwrap().days(), -10958);
}

#[test]
fn date_leap_day_roundtrip() {
    let date = Date::from_ymd(2024, 2, 29).unwrap();
    assert_eq!(date.to_ymd(), (2024, 2, 29));
    assert_eq!(date.to_string(), "2024-02-29");
    assert_eq!(date.to_string().parse::<Date>().unwrap(), date);
}

#[test]
fn date_rejects_invalid_days() {
    assert!(Date::from_ymd(2023, 2, 29).is_err());
    assert!(Date::from_ymd(2024, 13, 1).is_err());
    assert!(Date::from_ymd(2024, 4, 31).is_err());
    assert!(Date::from_ymd(2024, 1, 0).is_err());
    assert!("2024-02-30".parse::<Date>().is_err());
}

#[test]
fn date_display_and_add_days() {
    let date = Date::from_ymd(1999, 12, 31).unwrap();
    assert_eq!(date.to_string(), "1999-12-31");
    assert_eq!(date.add_days(1).unwrap().to_string(), "2000-01-01");
}

#[test]
fn date_property_roundtrips() {
    // Exhaustive over 1900..=2100, then a coarse sweep of every year.
    for year in 1900..=2100 {
        for month in 1..=12 {
            for day in 1..=31 {
                if let Ok(date) = Date::from_ymd(year, month, day) {
                    assert_eq!(date.to_ymd(), (year, month, day));
                    assert_eq!(date.to_string().parse::<Date>().unwrap(), date);
                }
            }
        }
    }
    for year in 1..=9999 {
        let date = Date::from_ymd(year, 1, 15).unwrap();
        assert_eq!(date.to_ymd(), (year, 1, 15));
        assert_eq!(date.to_string().parse::<Date>().unwrap(), date);
    }
}

#[test]
fn time_parses_and_displays() {
    let time: Time = "04:05:06.789".parse().unwrap();
    assert_eq!(
        time.micros(),
        ((4 * 3600 + 5 * 60 + 6) * 1_000_000) + 789_000
    );
    assert_eq!(time.to_string(), "04:05:06.789");
    assert_eq!(time.hms_micro(), (4, 5, 6, 789_000));
}

#[test]
fn time_trims_fraction_trailing_zeros() {
    let time: Time = "00:00:01.500000".parse().unwrap();
    assert_eq!(time.to_string(), "00:00:01.5");
}

#[test]
fn time_accepts_postgres_edge_cases() {
    assert_eq!("24:00:00".parse::<Time>().unwrap(), Time::MAX);
    assert_eq!("12:00:60".parse::<Time>().unwrap().to_string(), "12:01:00");
    assert_eq!("123456".parse::<Time>().unwrap().to_string(), "12:34:56");
    assert_eq!("12:34".parse::<Time>().unwrap().to_string(), "12:34:00");
    assert!("25:00:00".parse::<Time>().is_err());
    assert!("12:60:00".parse::<Time>().is_err());
    assert!(Time::from_micros(86_400_000_001).is_err());
    assert!(Time::from_hms_micro(1, 2, 3, 1_000_000).is_err());
}

#[test]
fn timestamp_epoch_and_negative() {
    assert_eq!(Timestamp::POSTGRES_EPOCH.to_string(), "2000-01-01 00:00:00");
    assert_eq!(
        Timestamp::from_micros(-1).to_string(),
        "1999-12-31 23:59:59.999999"
    );
}

#[test]
fn timestamp_roundtrips() {
    for micros in [
        0,
        1,
        -1,
        1_000_000,
        -1_000_000,
        951_782_400_000_000,
        -951_782_400_000_000,
    ] {
        let timestamp = Timestamp::from_micros(micros);
        let text = timestamp.to_string();
        assert_eq!(text.parse::<Timestamp>().unwrap(), timestamp);
    }
}

#[test]
fn timestamp_property_roundtrips() {
    // Sweep day numbers across the supported civil range with a sub-day offset.
    for days in (-700_000..=2_800_000).step_by(9_973) {
        let micros = i64::from(days) * 86_400_000_000 + 45_296_000_000;
        let timestamp = Timestamp::from_micros(micros);
        let (year, _, _) = timestamp.date().to_ymd();
        if !(1..=9999).contains(&year) {
            continue;
        }
        assert_eq!(
            timestamp.to_string().parse::<Timestamp>().unwrap(),
            timestamp
        );
    }
}

#[test]
fn timestamp_with_timezone_displays_offset() {
    let value = TimestampTz::from_micros(0);
    assert_eq!(value.to_string(), "2000-01-01 00:00:00+00");
    assert_eq!(
        "2000-01-01 00:00:00+00".parse::<TimestampTz>().unwrap(),
        value
    );
    assert_eq!(
        "2000-01-01 00:00:00Z".parse::<TimestampTz>().unwrap(),
        value
    );
}

#[test]
fn interval_parses_day_and_time() {
    let interval: Interval = "1 day 02:03:04".parse().unwrap();
    assert_eq!(interval.days, 1);
    assert_eq!(interval.micros, 7_384_000_000);
    assert_eq!(interval.to_string(), "1 day 02:03:04");
}

#[test]
fn interval_parses_months_years_and_fraction() {
    let interval: Interval = "1 year 2 mons 3 days 04:05:06.5".parse().unwrap();
    assert_eq!(interval.months, 14);
    assert_eq!(interval.days, 3);
    let text = interval.to_string();
    assert_eq!(text, "1 year 2 mons 3 days 04:05:06.5");
    assert_eq!(text.parse::<Interval>().unwrap(), interval);
}

#[test]
fn interval_negative_time_roundtrips() {
    let interval = Interval::new(0, 0, -7_384_500_000);
    assert_eq!(interval.to_string(), "-02:03:04.5");
    assert_eq!(interval.to_string().parse::<Interval>().unwrap(), interval);
}

#[test]
fn interval_zero_and_units() {
    assert_eq!(Interval::default().to_string(), "00:00:00");
    assert_eq!("1 mon".parse::<Interval>().unwrap().months, 1);
    assert_eq!("2 weeks".parse::<Interval>().unwrap().days, 14);
    assert_eq!("1.5 seconds".parse::<Interval>().unwrap().micros, 1_500_000);
    assert_eq!(
        "90 minutes".parse::<Interval>().unwrap().micros,
        5_400_000_000
    );
}

#[test]
fn interval_rejects_garbage() {
    assert!("".parse::<Interval>().is_err());
    assert!("1 fortnight".parse::<Interval>().is_err());
    assert!("02:99:00".parse::<Interval>().is_err());
    assert!("1".parse::<Interval>().is_err());
}

#[test]
fn datum_null_and_boolean_display() {
    assert_eq!(Datum::Null.to_string(), "NULL");
    assert!(Datum::Null.is_null());
    assert_eq!(Datum::Bool(true).to_string(), "t");
    assert_eq!(Datum::Bool(false).to_string(), "f");
}

#[test]
fn datum_array_display() {
    let array = Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Null]);
    assert_eq!(array.to_string(), "{1,2,NULL}");
    assert_eq!(Datum::Array(vec![]).to_string(), "{}");
}

#[test]
fn datum_nested_array_display() {
    let array = Datum::Array(vec![
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)]),
        Datum::Array(vec![Datum::Int4(3), Datum::Null]),
    ]);
    assert_eq!(array.to_string(), "{{1,2},{3,NULL}}");
}

#[test]
fn datum_array_quotes_elements() {
    let array = Datum::Array(vec![
        Datum::Text("hello world".to_owned()),
        Datum::Text("NULL".to_owned()),
        Datum::Text("plain".to_owned()),
        Datum::Text(String::new()),
        Datum::Text("a\"b\\c".to_owned()),
    ]);
    assert_eq!(
        array.to_string(),
        r#"{"hello world","NULL",plain,"","a\"b\\c"}"#
    );
}

#[test]
fn datum_bytea_display() {
    assert_eq!(
        Datum::Bytea(vec![0xde, 0xad, 0xbe, 0xef]).to_string(),
        "\\xdeadbeef"
    );
    assert_eq!(Datum::Bytea(vec![]).to_string(), "\\x");
}

#[test]
fn datum_float_display() {
    assert_eq!(Datum::Float4(1.5).to_string(), "1.5");
    assert_eq!(Datum::Float8(2.25).to_string(), "2.25");
    assert_eq!(Datum::Float8(f64::NAN).to_string(), "NaN");
    assert_eq!(Datum::Float8(f64::INFINITY).to_string(), "Infinity");
    assert_eq!(Datum::Float8(f64::NEG_INFINITY).to_string(), "-Infinity");
}

#[test]
fn datum_numeric_and_text_display() {
    assert_eq!(Datum::Numeric("1.50".parse().unwrap()).to_string(), "1.50");
    assert_eq!(Datum::Text("hello".to_owned()).to_string(), "hello");
    assert_eq!(Datum::Json("{\"a\":1}".to_owned()).to_string(), "{\"a\":1}");
}

#[test]
fn datum_oid_mapping() {
    assert_eq!(Datum::Bool(true).type_oid(), oid::OID_BOOL);
    assert_eq!(Datum::Int2(1).type_oid(), oid::OID_INT2);
    assert_eq!(Datum::Int4(1).type_oid(), oid::OID_INT4);
    assert_eq!(Datum::Int8(1).type_oid(), oid::OID_INT8);
    assert_eq!(Datum::Text("x".to_owned()).type_oid(), oid::OID_TEXT);
    assert_eq!(Datum::Jsonb("{}".to_owned()).type_oid(), oid::OID_JSONB);
    assert_eq!(Datum::Null.type_oid(), oid::OID_INVALID);
    assert_eq!(Datum::Array(vec![]).type_oid(), oid::OID_INVALID);
}

#[test]
fn datum_type_names() {
    assert_eq!(Datum::Null.type_name(), "null");
    assert_eq!(Datum::Bool(true).type_name(), "bool");
    assert_eq!(
        Datum::TimestampTz(TimestampTz::from_micros(0)).type_name(),
        "timestamptz"
    );
    assert_eq!(Datum::Array(vec![]).type_name(), "array");
}

#[test]
fn oid_constants_match_postgresql() {
    assert_eq!(oid::OID_BOOL, 16);
    assert_eq!(oid::OID_BYTEA, 17);
    assert_eq!(oid::OID_CHAR, 18);
    assert_eq!(oid::OID_NAME, 19);
    assert_eq!(oid::OID_INT8, 20);
    assert_eq!(oid::OID_INT2, 21);
    assert_eq!(oid::OID_INT4, 23);
    assert_eq!(oid::OID_TEXT, 25);
    assert_eq!(oid::OID_OID, 26);
    assert_eq!(oid::OID_JSON, 114);
    assert_eq!(oid::OID_FLOAT4, 700);
    assert_eq!(oid::OID_FLOAT8, 701);
    assert_eq!(oid::OID_DATE, 1082);
    assert_eq!(oid::OID_TIME, 1083);
    assert_eq!(oid::OID_TIMESTAMP, 1114);
    assert_eq!(oid::OID_TIMESTAMPTZ, 1184);
    assert_eq!(oid::OID_INTERVAL, 1186);
    assert_eq!(oid::OID_NUMERIC, 1700);
    assert_eq!(oid::OID_UUID, 2950);
    assert_eq!(oid::OID_JSONB, 3802);
}

#[test]
fn error_displays_and_is_std_error() {
    let error: Box<dyn std::error::Error> = Box::new(TypeError::NumericOverflow);
    assert_eq!(error.to_string(), "numeric value is out of range");
    assert_eq!(TypeError::DivisionByZero.to_string(), "division by zero");
    assert_eq!(
        TypeError::InvalidInput("bad".to_owned()).to_string(),
        "invalid input syntax: bad"
    );
}
