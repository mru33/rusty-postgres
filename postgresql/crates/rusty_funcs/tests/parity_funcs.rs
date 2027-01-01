//! Parity tests for time types, casting, operators, strings, arrays, ranges,
//! network types and bit strings.

use rusty_funcs::{FuncError, Registry, cast};
use rusty_types::datetime::Interval;
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BIT, OID_DATE, OID_INT4, OID_INTERVAL, OID_MACADDR, OID_MACADDR8, OID_NAME, OID_NUMERIC,
    OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
};
use rusty_types::typeio::TypeIo;

fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

fn datetime(oid: u32, value: &str) -> Datum {
    TypeIo::from_text(oid, value).unwrap()
}

fn timetz(value: &str) -> Datum {
    datetime(OID_TIMETZ, value)
}

fn time(value: &str) -> Datum {
    datetime(OID_TIME, value)
}

fn date(value: &str) -> Datum {
    datetime(OID_DATE, value)
}

fn timestamp(value: &str) -> Datum {
    datetime(OID_TIMESTAMP, value)
}

fn interval(value: &str) -> Datum {
    datetime(OID_INTERVAL, value)
}

fn int_array(values: &[i32]) -> Datum {
    Datum::Array(values.iter().map(|value| Datum::Int4(*value)).collect())
}

#[test]
fn timetz_casts_and_io() {
    assert_eq!(
        cast(&text("12:34:56+02"), OID_TIMETZ).unwrap(),
        timetz("12:34:56+02")
    );
    assert_eq!(
        cast(&time("12:34:56"), OID_TIMETZ).unwrap(),
        timetz("12:34:56+00")
    );
    assert_eq!(
        cast(&timetz("12:34:56+02"), OID_TIME).unwrap(),
        time("12:34:56")
    );
    assert_eq!(
        cast(&timetz("12:34:56+02"), OID_TEXT).unwrap(),
        text("12:34:56+02")
    );
    assert_eq!(
        call(&Registry::bootstrap(), "timetz", &[time("01:02:03.5")]),
        timetz("01:02:03.5+00")
    );
    assert_eq!(
        call(&Registry::bootstrap(), "time", &[timetz("01:02:03.5-05")]),
        time("01:02:03.5")
    );
    let error = cast(&text("12:00:00+16:00"), OID_TIMETZ).unwrap_err();
    assert_eq!(error.sqlstate(), "22009");
}

#[test]
fn timetz_operators_and_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "=",
            &[timetz("12:34:56+02"), timetz("12:34:56+02")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "=",
            &[timetz("12:34:56+02"), timetz("10:34:56+00")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "<",
            &[timetz("12:34:56+02"), timetz("12:34:56+01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "+", &[timetz("12:34:56+02"), interval("1 hour")]),
        timetz("13:34:56+02")
    );
    assert_eq!(
        call(&registry, "+", &[interval("1 hour"), timetz("12:34:56+02")]),
        timetz("13:34:56+02")
    );
    assert_eq!(
        call(
            &registry,
            "-",
            &[timetz("12:34:56+02"), interval("15 hours 30 minutes")]
        ),
        timetz("21:04:56+02")
    );
    assert_eq!(
        call(
            &registry,
            "date_part",
            &[text("epoch"), timetz("12:34:56+02")]
        ),
        Datum::Float8(38096.0)
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("timezone"), timetz("12:34:56+02")]
        )
        .to_string(),
        "7200"
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("timezone_hour"), timetz("12:34:56+02")]
        )
        .to_string(),
        "2"
    );
    assert_eq!(
        call(
            &registry,
            "timezone",
            &[text("America/New_York"), timetz("12:34:56+02")]
        )
        .to_string()
        .split(':')
        .count(),
        3
    );
    assert_eq!(
        call(&registry, "timezone", &[timetz("12:34:56+02")]),
        timetz("10:34:56+00")
    );
}

#[test]
fn time_operators_and_fields() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "+", &[time("12:00:00"), interval("1 hour")]),
        time("13:00:00")
    );
    assert_eq!(
        call(&registry, "+", &[interval("1 hour"), time("12:00:00")]),
        time("13:00:00")
    );
    assert_eq!(
        call(&registry, "-", &[time("12:00:00"), interval("3 hours")]),
        time("09:00:00")
    );
    assert_eq!(
        call(&registry, "-", &[time("01:00:00"), time("23:00:00")]),
        interval("-22:00:00")
    );
    assert_eq!(
        call(&registry, "+", &[time("23:00:00"), interval("2 hours")]),
        time("01:00:00")
    );
    assert_eq!(
        call(&registry, "date_part", &[text("hour"), time("24:00:00")]),
        Datum::Float8(24.0)
    );
    assert_eq!(
        call(&registry, "=", &[time("24:00:00"), time("24:00:00")]),
        Datum::Bool(true)
    );
}

#[test]
fn date_and_interval_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "+", &[date("2024-01-01"), interval("1 month")]),
        timestamp("2024-02-01 00:00:00")
    );
    assert_eq!(
        call(&registry, "+", &[date("2024-01-31"), interval("1 month")]),
        timestamp("2024-02-29 00:00:00")
    );
    assert_eq!(
        call(&registry, "+", &[date("2024-01-01"), time("12:34:56")]),
        timestamp("2024-01-01 12:34:56")
    );
    assert_eq!(
        call(&registry, "+", &[date("2024-01-01"), timetz("12:34:56+02")]).to_string(),
        "2024-01-01 10:34:56+00"
    );
    assert_eq!(
        call(&registry, "+", &[interval("1 day"), interval("2 hours")]),
        interval("1 day 02:00:00")
    );
    assert_eq!(
        call(&registry, "-", &[interval("1 day"), interval("2 hours")]),
        interval("1 day -02:00:00")
    );
    assert_eq!(
        call(&registry, "*", &[interval("1 mon"), Datum::Float8(1.5)]),
        interval("1 mon 15 days")
    );
    assert_eq!(
        call(&registry, "*", &[Datum::Float8(1.5), interval("1 mon")]),
        interval("1 mon 15 days")
    );
    assert_eq!(
        call(&registry, "/", &[interval("1 day"), Datum::Float8(2.0)]),
        interval("12:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "interval_mul",
            &[interval("1 day"), Datum::Float8(2.5)]
        ),
        interval("2 days 12:00:00")
    );
    assert_eq!(
        call(&registry, "interval_um", &[interval("1 day 2 hours")]),
        interval("-1 days -02:00:00")
    );
}

#[test]
fn isfinite_and_datetime_output_styles() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "isfinite", &[date("2024-01-01")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "isfinite", &[date("infinity")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "isfinite", &[timestamp("infinity")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "isfinite", &[interval("1 day")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "isfinite", &[interval("infinity")]),
        Datum::Bool(false)
    );

    use rusty_types::output::{IntervalStyle, format_interval};
    assert_eq!(
        format_interval(
            Interval::new(14, 3, 14_706_000_000),
            IntervalStyle::Postgres
        ),
        "1 year 2 mons 3 days 04:05:06"
    );
    assert_eq!(
        format_interval(Interval::INFINITY, IntervalStyle::Iso8601),
        "infinity"
    );
}

#[test]
fn interval_extract_fields() {
    let registry = Registry::bootstrap();
    let value = interval("1 year 2 mons 3 days 04:05:06.789");
    for (field, expected) in [
        ("year", "1"),
        ("month", "2"),
        ("day", "3"),
        ("hour", "4"),
        ("minute", "5"),
        ("second", "6.789000"),
        ("milliseconds", "6789.000"),
        ("microseconds", "6789000"),
        ("epoch", "37015506.789000"),
    ] {
        assert_eq!(
            call(&registry, "extract", &[text(field), value.clone()]).to_string(),
            expected,
            "field {field}"
        );
    }
}

#[test]
fn extract_date_part_common_fields() {
    let registry = Registry::bootstrap();
    let ts = timestamp("2001-02-16 20:38:40.123456");
    let d = date("2001-02-16");
    let tm = time("20:38:40.123456");

    for (field, expected) in [
        ("year", "2001"),
        ("month", "2"),
        ("day", "16"),
        ("hour", "20"),
        ("minute", "38"),
        ("second", "40.123456"),
        ("epoch", "982355920.123456"),
    ] {
        assert_eq!(
            call(&registry, "extract", &[text(field), ts.clone()]).to_string(),
            expected,
            "extract {field} from timestamp"
        );
        assert_eq!(
            call(&registry, "date_part", &[text(field), ts.clone()]),
            Datum::Float8(expected.parse::<f64>().unwrap()),
            "date_part {field} from timestamp"
        );
    }

    for (field, expected) in [("year", "2001"), ("month", "2"), ("day", "16"), ("epoch", "982281600")] {
        assert_eq!(
            call(&registry, "extract", &[text(field), d.clone()]).to_string(),
            expected,
            "extract {field} from date"
        );
        assert_eq!(
            call(&registry, "date_part", &[text(field), d.clone()]),
            Datum::Float8(expected.parse::<f64>().unwrap()),
            "date_part {field} from date"
        );
    }

    for field in ["hour", "minute", "second"] {
        let err = call_err(&registry, "extract", &[text(field), d.clone()]);
        assert_eq!(err.sqlstate(), "0A000", "field {field} on date");
        assert!(
            err.to_string()
                .contains(&format!("unit \"{field}\" not supported for type date")),
            "unexpected error for date {field}: {err}"
        );
        let err = call_err(&registry, "date_part", &[text(field), d.clone()]);
        assert_eq!(err.sqlstate(), "0A000");
    }

    for (field, expected) in [
        ("hour", "20"),
        ("minute", "38"),
        ("second", "40.123456"),
        ("epoch", "74320.123456"),
    ] {
        assert_eq!(
            call(&registry, "extract", &[text(field), tm.clone()]).to_string(),
            expected,
            "extract {field} from time"
        );
        assert_eq!(
            call(&registry, "date_part", &[text(field), tm.clone()]),
            Datum::Float8(expected.parse::<f64>().unwrap()),
            "date_part {field} from time"
        );
    }

    for field in ["year", "month", "day"] {
        let err = call_err(&registry, "extract", &[text(field), tm.clone()]);
        assert_eq!(err.sqlstate(), "0A000", "field {field} on time");
        assert!(
            err.to_string()
                .contains(&format!("unit \"{field}\" not supported for type time without time zone")),
            "unexpected error for time {field}: {err}"
        );
    }
}

#[test]
fn extract_field_aliases_match_postgres() {
    let registry = Registry::bootstrap();
    let ts = timestamp("2024-03-15 13:14:15.123456");
    for (field, expected) in [
        ("yr", "2024"),
        ("hrs", "13"),
        ("min", "14"),
        ("mins", "14"),
        ("sec", "15.123456"),
        ("secs", "15.123456"),
        ("ms", "15123.456"),
        ("msec", "15123.456"),
        ("us", "15123456"),
        ("usec", "15123456"),
        ("mon", "3"),
        ("dec", "202"),
        ("decs", "202"),
        ("mil", "3"),
        ("millennia", "3"),
        ("qtr", "1"),
        ("w", "11"),
        ("y", "2024"),
        ("d", "15"),
        ("h", "13"),
        ("m", "14"),
        ("s", "15.123456"),
    ] {
        assert_eq!(
            call(&registry, "date_part", &[text(field), ts.clone()]).to_string(),
            expected,
            "field {field}"
        );
    }
    assert!(matches!(
        registry.call("date_part", &[text("quarters"), ts.clone()]),
        Err(FuncError::InvalidArgument(_))
    ));
    assert!(matches!(
        registry.call("date_part", &[text("isodows"), ts]),
        Err(FuncError::InvalidArgument(_))
    ));
}

#[test]
fn interval_quarter_uses_month_component() {
    let registry = Registry::bootstrap();
    for (value, expected) in [
        ("1 year 2 mons", "1"),
        ("14 months", "1"),
        ("11 months", "4"),
        ("12 months", "1"),
        ("-4 months", "0"),
    ] {
        assert_eq!(
            call(&registry, "extract", &[text("quarter"), interval(value)]).to_string(),
            expected,
            "interval {value}"
        );
    }
}

#[test]
fn timezone_conversions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "timezone",
            &[
                text("America/New_York"),
                datetime(OID_TIMESTAMPTZ, "2024-01-01 12:00:00+00")
            ]
        ),
        timestamp("2024-01-01 07:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "timezone",
            &[
                text("UTC"),
                datetime(OID_TIMESTAMPTZ, "2024-07-01 12:00:00+00")
            ]
        ),
        timestamp("2024-07-01 12:00:00")
    );
}

#[test]
fn network_operators_and_functions() {
    let registry = Registry::bootstrap();
    let a = datetime(rusty_types::oid::OID_INET, "192.168.1.5/24");
    let b = datetime(rusty_types::oid::OID_INET, "192.168.1.5/24");
    let host = datetime(rusty_types::oid::OID_INET, "192.168.1.5/32");
    let net = datetime(rusty_types::oid::OID_INET, "192.168.1.0/24");
    assert_eq!(call(&registry, "=", &[a.clone(), b]), Datum::Bool(true));
    assert_eq!(
        call(&registry, "<", &[host.clone(), net.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "<<", &[host.clone(), net.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<<=", &[net.clone(), net.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, ">>", &[net.clone(), host.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, ">>=", &[net.clone(), host.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "&&", &[net.clone(), host.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "&",
            &[
                datetime(rusty_types::oid::OID_INET, "192.168.1.5"),
                datetime(rusty_types::oid::OID_INET, "255.255.255.0")
            ]
        )
        .to_string(),
        "192.168.1.0"
    );
    assert_eq!(
        call(
            &registry,
            "|",
            &[
                datetime(rusty_types::oid::OID_INET, "192.168.1.0"),
                datetime(rusty_types::oid::OID_INET, "0.0.0.255")
            ]
        )
        .to_string(),
        "192.168.1.255"
    );
    assert_eq!(
        call(
            &registry,
            "~",
            &[datetime(rusty_types::oid::OID_INET, "192.168.1.5")]
        )
        .to_string(),
        "63.87.254.250"
    );
    assert_eq!(
        call(&registry, "+", &[a.clone(), Datum::Int8(300)]).to_string(),
        "192.168.2.49/24"
    );
    assert_eq!(
        call(
            &registry,
            "-",
            &[
                datetime(rusty_types::oid::OID_INET, "192.168.1.5/24"),
                datetime(rusty_types::oid::OID_INET, "192.168.1.1/30")
            ]
        ),
        Datum::Int8(4)
    );
    assert_eq!(
        call(&registry, "hostmask", &[a.clone()]),
        datetime(rusty_types::oid::OID_INET, "0.0.0.255")
    );
    assert_eq!(
        call(&registry, "inet_merge", &[a.clone(), net.clone()]),
        datetime(rusty_types::oid::OID_CIDR, "192.168.1.0/24")
    );
    assert_eq!(
        call(&registry, "inet_same_family", &[a.clone(), net.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "set_masklen",
            &[
                datetime(rusty_types::oid::OID_CIDR, "10.1.2.0/24"),
                Datum::Int4(16)
            ]
        ),
        datetime(rusty_types::oid::OID_CIDR, "10.1.0.0/16")
    );

    // macaddr
    let mac = cast(&text("08:00:2b:01:02:03"), OID_MACADDR).unwrap();
    let mask = cast(&text("ff:00:00:00:00:00"), OID_MACADDR).unwrap();
    assert_eq!(
        call(&registry, "&", &[mac.clone(), mask]),
        cast(&text("08:00:00:00:00:00"), OID_MACADDR).unwrap()
    );
    assert_eq!(
        call(&registry, "~", &[mac.clone()]).to_string(),
        "f7:ff:d4:fe:fd:fc"
    );
    assert_eq!(
        call(&registry, "trunc", &[mac.clone()]).to_string(),
        "08:00:2b:00:00:00"
    );
    let mac8 = cast(&text("08:00:2b:01:02:03"), OID_MACADDR8).unwrap();
    assert_eq!(mac8.to_string(), "08:00:2b:ff:fe:01:02:03");
    assert_eq!(
        call(&registry, "macaddr", &[mac8.clone()]).to_string(),
        "08:00:2b:01:02:03"
    );
    assert_eq!(
        call(&registry, "trunc", &[mac8.clone()]).to_string(),
        "08:00:2b:00:00:00:00:00"
    );
    assert_eq!(
        call(&registry, "macaddr8_set7bit", &[mac8]).to_string(),
        "0a:00:2b:ff:fe:01:02:03"
    );
}

#[test]
fn bit_and_varbit_functions() {
    let registry = Registry::bootstrap();
    let bit = |value: &str| TypeIo::from_text(OID_BIT, value).unwrap();
    let varbit = |value: &str| TypeIo::from_text(rusty_types::oid::OID_VARBIT, value).unwrap();

    assert_eq!(call(&registry, "length", &[bit("10101")]), Datum::Int4(5));
    assert_eq!(
        call(&registry, "bit_length", &[bit("10101")]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "octet_length", &[bit("101010101")]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "bit_count", &[bit("10101")]),
        Datum::Int8(3)
    );
    assert_eq!(
        call(&registry, "&", &[bit("10101"), bit("11001")]),
        bit("10001")
    );
    assert_eq!(
        call(&registry, "|", &[bit("10101"), bit("11001")]),
        bit("11101")
    );
    assert_eq!(
        call(&registry, "#", &[bit("10101"), bit("11001")]),
        bit("01100")
    );
    assert_eq!(call(&registry, "~", &[bit("10101")]), bit("01010"));
    assert_eq!(
        call(&registry, "<<", &[bit("101"), Datum::Int4(2)]),
        bit("100")
    );
    assert_eq!(
        call(&registry, ">>", &[bit("101"), Datum::Int4(1)]),
        bit("010")
    );
    assert_eq!(
        call(&registry, "||", &[bit("101"), bit("11")]),
        varbit("10111")
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[bit("101010"), Datum::Int4(2), Datum::Int4(3)]
        ),
        bit("010")
    );
    assert_eq!(
        call(&registry, "position", &[bit("10"), bit("101010")]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[bit("10101"), bit("11"), Datum::Int4(2), Datum::Int4(2)]
        ),
        bit("11101")
    );
    assert_eq!(
        call(&registry, "get_bit", &[bit("101"), Datum::Int4(1)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "set_bit",
            &[bit("101"), Datum::Int4(1), Datum::Int4(0)]
        ),
        bit("101")
    );
    assert_eq!(
        call(&registry, "=", &[bit("101"), bit("101")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<", &[bit("10"), bit("11")]),
        Datum::Bool(true)
    );
    assert_eq!(call(&registry, "int4", &[bit("101")]), Datum::Int4(5));
    assert_eq!(cast(&bit("101"), OID_INT4).unwrap(), Datum::Int4(5));
    assert_eq!(
        cast(&Datum::Int4(5), OID_BIT).unwrap(),
        bit("00000000000000000000000000000101")
    );
}

#[test]
fn arrays_additional_functions_and_operators() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "trim_array",
            &[int_array(&[1, 2, 3, 4]), Datum::Int4(1)]
        ),
        int_array(&[1, 2, 3])
    );
    assert_eq!(
        call(&registry, "array_reverse", &[int_array(&[1, 2, 3])]),
        int_array(&[3, 2, 1])
    );
    assert_eq!(
        call(
            &registry,
            "array_sample",
            &[int_array(&[1, 2, 3]), Datum::Int4(2)]
        ),
        int_array(&[1, 2])
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[int_array(&[1, 2, 1, 3]), Datum::Int4(1), Datum::Int4(2)]
        ),
        Datum::Int4(3)
    );
    assert_eq!(
        call(
            &registry,
            "array_fill",
            &[Datum::Int4(7), int_array(&[2, 3])]
        ),
        Datum::Array(vec![int_array(&[7, 7, 7]), int_array(&[7, 7, 7])])
    );
    assert_eq!(
        call(
            &registry,
            "@>",
            &[int_array(&[1, 2, 3]), int_array(&[2, 3])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "<@",
            &[int_array(&[2, 3]), int_array(&[1, 2, 3])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "&&", &[int_array(&[1, 2]), int_array(&[2, 3])]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "=", &[int_array(&[1, 2]), int_array(&[1, 2])]),
        Datum::Bool(true)
    );
}

#[test]
fn range_and_multirange_extra_operators() {
    let registry = Registry::bootstrap();
    let range = |value: &str| TypeIo::from_text(rusty_types::oid::OID_INT4RANGE, value).unwrap();
    let multi =
        |value: &str| TypeIo::from_text(rusty_types::oid::OID_INT4MULTIRANGE, value).unwrap();
    assert_eq!(
        call(&registry, "@>", &[range("[1,5)"), Datum::Int4(3)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@>", &[range("[1,5)"), Datum::Int4(5)]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "<@", &[Datum::Int4(3), range("[1,5)")]),
        Datum::Bool(true)
    );
    assert_eq!(call(&registry, "int4multirange", &[]), multi("{}"));
    assert_eq!(
        call(&registry, "int4multirange", &[range("[1,3)")]),
        multi("{[1,3)}")
    );
    assert_eq!(
        call(
            &registry,
            "int4multirange",
            &[range("[1,3)"), range("[5,7)")]
        ),
        multi("{[1,3),[5,7)}")
    );
    let value = multi("{[1,3),[5,7)}");
    assert_eq!(call(&registry, "lower", &[value.clone()]), Datum::Int4(1));
    assert_eq!(call(&registry, "upper", &[value.clone()]), Datum::Int4(7));
    assert_eq!(
        call(&registry, "isempty", &[value.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "@>", &[value.clone(), Datum::Int4(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@>", &[value.clone(), Datum::Int4(4)]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "@>", &[value.clone(), range("[2,3)")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<@", &[range("[2,3)"), value.clone()]),
        Datum::Bool(true)
    );
    let error = call_err(&registry, "-", &[range("[1,5)"), range("[2,4)")]);
    assert_eq!(
        error.to_string(),
        "result of range difference would not be contiguous"
    );
}

#[test]
fn string_formatting_and_parsing() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "format",
            &[text("%5s|%-5s|%05s"), text("a"), text("b"), text("c")]
        ),
        text("    a|b    |    c")
    );
    assert_eq!(
        call(
            &registry,
            "format",
            &[text("%2$s %1$s"), text("x"), text("y")]
        ),
        text("y x")
    );
    let format_error = call_err(&registry, "format", &[text("%s %s"), text("x")]);
    assert_eq!(
        format_error,
        FuncError::InvalidArgument("too few arguments for format()".into())
    );
    assert_eq!(
        call(&registry, "initcap", &[text("hello world")]),
        text("Hello World")
    );
    assert_eq!(
        call(
            &registry,
            "translate",
            &[text("12345"), text("143"), text("ax")]
        ),
        text("a2x5")
    );
    assert_eq!(
        call(&registry, "left", &[text("日本語"), Datum::Int4(2)]),
        text("日本")
    );
    assert_eq!(
        call(&registry, "right", &[text("日本語"), Datum::Int4(2)]),
        text("本語")
    );
    assert_eq!(
        call(&registry, "md5", &[text("abc")]),
        text("900150983cd24fb0d6963f7d28e17f72")
    );
    assert_eq!(
        call(
            &registry,
            "encode",
            &[Datum::Bytea(vec![0xde, 0xad]), text("hex")]
        ),
        text("dead")
    );
    assert_eq!(
        call(&registry, "decode", &[text("dead"), text("hex")]),
        Datum::Bytea(vec![0xde, 0xad])
    );
    assert_eq!(
        call(&registry, "convert_to", &[text("abc"), text("UTF8")]),
        Datum::Bytea(vec![b'a', b'b', b'c'])
    );
    assert_eq!(
        call(
            &registry,
            "convert_from",
            &[Datum::Bytea(vec![b'a', b'b', b'c']), text("UTF8")]
        ),
        text("abc")
    );
    assert_eq!(
        call(
            &registry,
            "convert",
            &[
                Datum::Bytea(vec![b'a', b'b', b'c']),
                text("UTF8"),
                text("LATIN1")
            ]
        ),
        Datum::Bytea(vec![b'a', b'b', b'c'])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_table",
            &[text("a1b22c"), text("[0-9]+")]
        ),
        Datum::Array(vec![text("a"), text("b"), text("c")])
    );
}

#[test]
fn to_char_and_to_date_patterns() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[
                timestamp("2024-02-29 13:05:06.789"),
                text("YYYY-MM-DD HH24:MI:SS.MS US AM")
            ]
        ),
        text("2024-02-29 13:05:06.789 789000 PM")
    );
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[date("2024-02-29"), text("Day Mon DD YYYY")]
        ),
        text("Thursday  Feb 29 2024")
    );
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[
                interval("1 year 2 mons 3 days 04:05:06.789"),
                text("YYYY MM DD HH24 MI SS MS US")
            ]
        ),
        text("0001 02 03 04 05 06 789 789000")
    );
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[datetime(OID_NUMERIC, "1234.5"), text("FM9999.99")]
        ),
        text("1234.5")
    );
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[datetime(OID_NUMERIC, "1234.567"), text("FM9999.99")]
        ),
        text("1234.57")
    );
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[datetime(OID_NUMERIC, "1234.567"), text("990.99")]
        ),
        text("###.##")
    );
    for (pattern, input, expected) in [
        ("YYYY-MM-DD", "2024-02-29", "2024-02-29"),
        ("Mon DD, YYYY", "Feb 29, 2024", "2024-02-29"),
        ("YYYYMMDD", "20240229", "2024-02-29"),
        ("DD/MM/YYYY", "29/02/2024", "2024-02-29"),
        ("YYYY-DDD", "2024-60", "2024-02-29"),
    ] {
        assert_eq!(
            call(&registry, "to_date", &[text(input), text(pattern)]),
            date(expected),
            "pattern {pattern}"
        );
    }
    assert_eq!(
        call(
            &registry,
            "to_timestamp",
            &[
                text("2024-02-29 13:05:06.789"),
                text("YYYY-MM-DD HH24:MI:SS.MS")
            ]
        )
        .to_string(),
        "2024-02-29 13:05:06.789+00"
    );
    assert_eq!(
        call(&registry, "to_timestamp", &[Datum::Float8(0.0)]).to_string(),
        "1970-01-01 00:00:00+00"
    );
    assert_eq!(
        call(&registry, "to_timestamp", &[Datum::Float8(1_700_000_000.0)]).to_string(),
        "2023-11-14 22:13:20+00"
    );
    let error = call_err(
        &registry,
        "to_date",
        &[text("2024-13-01"), text("YYYY-MM-DD")],
    );
    assert_eq!(error.sqlstate(), "22008");
}

#[test]
fn text_to_name_implicit_cast_in_registry() {
    // A function whose only signature takes `name` must accept an untyped
    // text argument through the implicit text -> name cast.
    use rusty_funcs::FunctionDef;
    use rusty_funcs::{FunctionKind, Implementation, Volatility};

    fn takes_name(args: &[Datum]) -> Result<Datum, FuncError> {
        Ok(Datum::Text(args[0].to_string()))
    }

    let mut registry = Registry::new();
    registry
        .register(FunctionDef {
            oid: 1,
            name: "takes_name",
            args: &[OID_NAME],
            ret: OID_TEXT,
            kind: FunctionKind::Scalar,
            volatility: Volatility::Immutable,
            strict: true,
            implementation: Implementation::Scalar(takes_name),
        })
        .unwrap();
    let result = registry.call("takes_name", &[text("hello")]).unwrap();
    assert_eq!(result, text("hello"));
    let long = "a".repeat(80);
    let result = registry.call("takes_name", &[text(&long)]).unwrap();
    assert_eq!(result.to_string().len(), 63);
}

#[test]
fn date_trunc_unknown_unit_reports_type_name() {
    let registry = Registry::bootstrap();
    let ts = timestamp("2001-02-16 20:38:40");
    let tstz = datetime(OID_TIMESTAMPTZ, "2001-02-16 20:38:40+00");
    let iv = interval("1 day");

    let err = call_err(&registry, "date_trunc", &[text("bogus"), ts]);
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(
        err.to_string(),
        "unit \"bogus\" not recognized for type timestamp without time zone"
    );

    let err = call_err(&registry, "date_trunc", &[text("bogus"), tstz]);
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(
        err.to_string(),
        "unit \"bogus\" not recognized for type timestamp with time zone"
    );

    let err = call_err(&registry, "date_trunc", &[text("bogus"), iv]);
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(
        err.to_string(),
        "unit \"bogus\" not recognized for type interval"
    );
}
