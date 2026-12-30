//! Parity tests for timetz, time edge cases, infinities and type input
//! errors.

use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BIT, OID_CIDR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INTERVAL, OID_MACADDR,
    OID_MONEY, OID_NAME, OID_NUMERIC, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
    OID_TIMETZ_ARRAY, OID_UUID, OID_VARBIT,
};
use rusty_types::typeio::TypeIo;

fn timetz(text: &str) -> TimeTz {
    text.parse().unwrap()
}

#[test]
fn timetz_oid_constants_match_postgres() {
    assert_eq!(OID_TIMETZ, 1266);
    assert_eq!(OID_TIMETZ_ARRAY, 1270);
}

#[test]
fn timetz_parses_and_displays() {
    let value = timetz("12:34:56+02");
    assert_eq!(value.to_string(), "12:34:56+02");
    assert_eq!(value.offset_seconds(), 7200);
    assert_eq!(value.time().to_string(), "12:34:56");
    assert_eq!(value.utc_micros(), ((10 * 3600 + 34 * 60 + 56) * 1_000_000));

    assert_eq!(timetz("12:34:56-05:30").to_string(), "12:34:56-05:30");
    assert_eq!(timetz("12:34:56").to_string(), "12:34:56+00");
    assert_eq!(timetz("00:00:00Z").to_string(), "00:00:00+00");
    assert_eq!(timetz("12:00:00+02:30:15").to_string(), "12:00:00+02:30:15");
    assert_eq!(timetz("24:00:00+00").to_string(), "24:00:00+00");
    assert_eq!(
        TimeTz::from_hms_micro(1, 2, 3, 400_000, -1800)
            .unwrap()
            .to_string(),
        "01:02:03.4-00:30"
    );
}

#[test]
fn timetz_ordering_matches_postgres() {
    assert_ne!(timetz("12:34:56+02"), timetz("10:34:56+00"));
    assert_eq!(timetz("12:34:56+02"), timetz("12:34:56+02"));
    assert!(timetz("12:34:56+02") < timetz("12:34:56+01"));
    assert!(timetz("12:34:56+02") < timetz("13:34:56+02"));
    assert!(timetz("12:34:56+01") > timetz("12:34:56+02"));
}

#[test]
fn timetz_is_a_datum() {
    let datum = Datum::TimeTz(timetz("12:34:56+02"));
    assert_eq!(datum.type_oid(), OID_TIMETZ);
    assert_eq!(datum.type_name(), "timetz");
    assert_eq!(datum.to_string(), "12:34:56+02");
    assert_eq!(datum.to_jsonb().unwrap().to_string(), "\"12:34:56+02\"");
}

#[test]
fn timetz_text_and_binary_io() {
    let parsed = TypeIo::from_text(OID_TIMETZ, "12:34:56+02").unwrap();
    assert_eq!(parsed, Datum::TimeTz(timetz("12:34:56+02")));
    assert_eq!(TypeIo::to_text(&parsed).unwrap(), "12:34:56+02");

    // PostgreSQL timetz_send: int64 microseconds + int32 zone seconds west.
    let bytes = TypeIo::to_binary(&parsed).unwrap();
    assert_eq!(
        bytes,
        vec![
            0x00, 0x00, 0x00, 0x0a, 0x8b, 0xda, 0x1c, 0x00, 0xff, 0xff, 0xe3, 0xe0,
        ]
    );
    assert_eq!(TypeIo::from_binary(OID_TIMETZ, &bytes).unwrap(), parsed);

    let west = TypeIo::from_text(OID_TIMETZ, "12:34:56-05:30").unwrap();
    assert_eq!(
        TypeIo::to_binary(&west).unwrap(),
        vec![
            0x00, 0x00, 0x00, 0x0a, 0x8b, 0xda, 0x1c, 0x00, 0x00, 0x00, 0x4d, 0x58,
        ]
    );
}

#[test]
fn timetz_typmod_rounds_fraction() {
    let typmod = TypeIo::typmod_in(OID_TIMETZ, &["2"]).unwrap();
    let value = TypeIo::from_text_typmod(OID_TIMETZ, "12:34:56.5678+02", Some(typmod)).unwrap();
    assert_eq!(value.to_string(), "12:34:56.57+02");
    let typmod = TypeIo::typmod_in(OID_TIMETZ, &["0"]).unwrap();
    let value = TypeIo::from_text_typmod(OID_TIMETZ, "12:34:56.5678+02", Some(typmod)).unwrap();
    assert_eq!(value.to_string(), "12:34:57+02");
    assert_eq!(TypeIo::typmod_out(OID_TIMETZ, 2).unwrap(), "(2)");
}

#[test]
fn time_accepts_postgres_edge_cases() {
    assert_eq!("24:00:00".parse::<Time>().unwrap(), Time::MAX);
    assert_eq!("12:34".parse::<Time>().unwrap().to_string(), "12:34:00");
    assert_eq!("1234".parse::<Time>().unwrap().to_string(), "12:34:00");
    assert_eq!("123456".parse::<Time>().unwrap().to_string(), "12:34:56");
    assert_eq!("12:34:60".parse::<Time>().unwrap().to_string(), "12:35:00");
    assert_eq!(
        "12:34:56.1234567".parse::<Time>().unwrap().to_string(),
        "12:34:56.123457"
    );
    assert!("24:00:01".parse::<Time>().is_err());
    assert!("12:60:00".parse::<Time>().is_err());
}

#[test]
fn infinite_date_time_values() {
    let date: Date = "infinity".parse().unwrap();
    assert_eq!(date, Date::INFINITY);
    assert!(!date.is_finite());
    assert_eq!(date.to_string(), "infinity");
    assert_eq!(
        "-infinity".parse::<Date>().unwrap().to_string(),
        "-infinity"
    );
    assert_eq!(date.add_days(1).unwrap(), Date::INFINITY);

    let timestamp: Timestamp = "infinity".parse().unwrap();
    assert!(!timestamp.is_finite());
    assert_eq!(timestamp.to_string(), "infinity");
    assert_eq!(
        "-infinity".parse::<Timestamp>().unwrap().to_string(),
        "-infinity"
    );
    assert_eq!(
        timestamp.add_interval(Interval::new(0, 1, 0)).unwrap(),
        timestamp
    );

    let timestamptz: TimestampTz = "infinity".parse().unwrap();
    assert!(!timestamptz.is_finite());
    assert_eq!(timestamptz.to_string(), "infinity");
    assert_eq!(
        "-infinity".parse::<TimestampTz>().unwrap().to_string(),
        "-infinity"
    );

    let interval: Interval = "infinity".parse().unwrap();
    assert!(!interval.is_finite());
    assert_eq!(interval.to_string(), "infinity");
    assert_eq!(
        "-infinity".parse::<Interval>().unwrap().to_string(),
        "-infinity"
    );

    assert_eq!(
        TypeIo::to_binary(&Datum::Date(Date::INFINITY)).unwrap(),
        vec![0x7f, 0xff, 0xff, 0xff]
    );
    assert_eq!(
        TypeIo::to_binary(&Datum::Timestamp(Timestamp::INFINITY)).unwrap(),
        vec![0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
    );
}

#[test]
fn name_input_truncates_to_63_bytes() {
    let long = "a".repeat(100);
    let datum = TypeIo::from_text(OID_NAME, &long).unwrap();
    assert_eq!(datum.to_string().len(), 63);
    let binary = TypeIo::to_binary_oid(OID_NAME, &datum).unwrap();
    assert_eq!(binary.len(), 63);

    let text = "é".repeat(40);
    let datum = TypeIo::from_text(OID_NAME, &text).unwrap();
    let kept = datum.to_string();
    assert!(kept.len() <= 63);
    assert!(kept.chars().all(|character| character == 'é'));
}

#[test]
fn type_input_errors_match_postgres_sqlstates() {
    let cases: &[(u32, &str, &str, &str)] = &[
        (
            OID_DATE,
            "abc",
            "22007",
            "invalid input syntax for type date: \"abc\"",
        ),
        (
            OID_DATE,
            "2024-02-30",
            "22008",
            "date/time field value out of range: \"2024-02-30\"",
        ),
        (
            OID_TIME,
            "25:00:00",
            "22008",
            "date/time field value out of range: \"25:00:00\"",
        ),
        (
            OID_TIMESTAMP,
            "2024-02-30 00:00:00",
            "22008",
            "date/time field value out of range: \"2024-02-30 00:00:00\"",
        ),
        (
            OID_TIMESTAMPTZ,
            "abc",
            "22007",
            "invalid input syntax for type timestamp with time zone: \"abc\"",
        ),
        (
            OID_TIMETZ,
            "abc",
            "22007",
            "invalid input syntax for type time with time zone: \"abc\"",
        ),
        (
            OID_TIMETZ,
            "12:00:00+16:00",
            "22009",
            "time zone displacement out of range: \"12:00:00+16:00\"",
        ),
        (
            OID_INTERVAL,
            "abc",
            "22007",
            "invalid input syntax for type interval: \"abc\"",
        ),
        (
            OID_INET,
            "abc",
            "22P02",
            "invalid input syntax for type inet: \"abc\"",
        ),
        (
            OID_CIDR,
            "192.168.1.5/24",
            "22P02",
            "invalid cidr value: \"192.168.1.5/24\"",
        ),
        (
            OID_MACADDR,
            "abc",
            "22P02",
            "invalid input syntax for type macaddr: \"abc\"",
        ),
        (
            OID_MONEY,
            "abc",
            "22P02",
            "invalid input syntax for type money: \"abc\"",
        ),
        (
            OID_UUID,
            "abc",
            "22P02",
            "invalid input syntax for type uuid: \"abc\"",
        ),
        (
            OID_NUMERIC,
            "1.2.3",
            "22P02",
            "invalid input syntax for type numeric: \"1.2.3\"",
        ),
        (
            OID_BIT,
            "2",
            "22P02",
            "invalid input syntax for type bit: \"2\"",
        ),
        (
            OID_VARBIT,
            "2",
            "22P02",
            "invalid input syntax for type bit varying: \"2\"",
        ),
        (
            OID_FLOAT4,
            "1e39",
            "22003",
            "\"1e39\" is out of range for type real",
        ),
        (
            OID_FLOAT4,
            "-1e39",
            "22003",
            "\"-1e39\" is out of range for type real",
        ),
        (
            OID_FLOAT4,
            "1e-60",
            "22003",
            "\"1e-60\" is out of range for type real",
        ),
        (
            OID_FLOAT8,
            "1e309",
            "22003",
            "\"1e309\" is out of range for type double precision",
        ),
        (
            OID_FLOAT8,
            "-1e309",
            "22003",
            "\"-1e309\" is out of range for type double precision",
        ),
        (
            OID_FLOAT8,
            "1e-400",
            "22003",
            "\"1e-400\" is out of range for type double precision",
        ),
    ];
    for (oid, input, sqlstate, message) in cases {
        let error = TypeIo::from_text(*oid, input).unwrap_err();
        assert_eq!(error.sqlstate(), *sqlstate, "oid {oid} input {input}");
        assert_eq!(error.message(), *message, "oid {oid} input {input}");
    }
}
