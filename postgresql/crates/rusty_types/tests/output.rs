//! Integration tests for output formatting settings.

use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::output::{
    ByteaOutput, DateOrder, DateStyle, IntervalStyle, OutputStyle, TimeZone, format_bytea,
    format_date, format_float4, format_float8, format_interval, format_time, format_timestamp,
    format_timestamp_tz,
};

fn sample_date() -> Date {
    Date::from_ymd(1997, 12, 17).unwrap()
}

fn sample_timestamp() -> Timestamp {
    Timestamp::from_date_time(sample_date(), Time::from_hms_micro(7, 37, 16, 0).unwrap()).unwrap()
}

#[test]
fn date_iso_style() {
    assert_eq!(
        format_date(sample_date(), DateStyle::Iso, DateOrder::Mdy),
        "1997-12-17"
    );
}

#[test]
fn date_sql_style_orders() {
    assert_eq!(
        format_date(sample_date(), DateStyle::Sql, DateOrder::Mdy),
        "12/17/1997"
    );
    assert_eq!(
        format_date(sample_date(), DateStyle::Sql, DateOrder::Dmy),
        "17/12/1997"
    );
    assert_eq!(
        format_date(sample_date(), DateStyle::Sql, DateOrder::Ymd),
        "1997/12/17"
    );
}

#[test]
fn date_postgres_style_orders() {
    assert_eq!(
        format_date(sample_date(), DateStyle::Postgres, DateOrder::Mdy),
        "Wed Dec 17 1997"
    );
    assert_eq!(
        format_date(sample_date(), DateStyle::Postgres, DateOrder::Dmy),
        "Wed 17 Dec 1997"
    );
    assert_eq!(
        format_date(sample_date(), DateStyle::Postgres, DateOrder::Ymd),
        "Wed 1997 Dec 17"
    );
}

#[test]
fn date_german_style() {
    assert_eq!(
        format_date(sample_date(), DateStyle::German, DateOrder::Mdy),
        "17.12.1997"
    );
    assert_eq!(
        format_date(sample_date(), DateStyle::German, DateOrder::Ymd),
        "17.12.1997"
    );
}

#[test]
fn timestamp_styles() {
    assert_eq!(
        format_timestamp(sample_timestamp(), DateStyle::Iso, DateOrder::Mdy),
        "1997-12-17 07:37:16"
    );
    assert_eq!(
        format_timestamp(sample_timestamp(), DateStyle::Sql, DateOrder::Mdy),
        "12/17/1997 07:37:16"
    );
    assert_eq!(
        format_timestamp(sample_timestamp(), DateStyle::Postgres, DateOrder::Mdy),
        "Wed Dec 17 07:37:16 1997"
    );
    assert_eq!(
        format_timestamp(sample_timestamp(), DateStyle::German, DateOrder::Mdy),
        "17.12.1997 07:37:16"
    );
}

#[test]
fn timestamp_with_timezone_offset() {
    let value = TimestampTz::from_micros(sample_timestamp().micros());
    let zone = TimeZone::from_offset_seconds(-8 * 3600);
    assert_eq!(
        format_timestamp_tz(value, DateStyle::Iso, DateOrder::Mdy, zone),
        "1997-12-17 07:37:16 -08"
    );
    assert_eq!(
        format_timestamp_tz(value, DateStyle::Iso, DateOrder::Mdy, TimeZone::UTC),
        "1997-12-17 07:37:16 +00"
    );
}

#[test]
fn timezone_offset_text() {
    assert_eq!(TimeZone::UTC.to_string(), "+00");
    assert_eq!(TimeZone::from_offset_seconds(-5 * 3600).to_string(), "-05");
    assert_eq!(
        TimeZone::from_offset_seconds(5 * 3600 + 30 * 60).to_string(),
        "+05:30"
    );
    assert_eq!(
        TimeZone::from_offset_seconds(-(5 * 3600 + 30 * 60 + 15)).to_string(),
        "-05:30:15"
    );
}

fn sample_interval() -> Interval {
    Interval::new(14, 3, 14_706_000_000)
}

#[test]
fn interval_postgres_style() {
    assert_eq!(
        format_interval(sample_interval(), IntervalStyle::Postgres),
        "1 year 2 mons 3 days 04:05:06"
    );
}

#[test]
fn interval_verbose_style() {
    assert_eq!(
        format_interval(sample_interval(), IntervalStyle::PostgresVerbose),
        "@ 1 year 2 mons 3 days 4 hours 5 mins 6 secs"
    );
}

#[test]
fn interval_iso_style() {
    assert_eq!(
        format_interval(sample_interval(), IntervalStyle::Iso8601),
        "P1Y2M3DT4H5M6S"
    );
}

#[test]
fn interval_sql_style() {
    assert_eq!(
        format_interval(sample_interval(), IntervalStyle::SqlStandard),
        "1-2 3 4:05:06"
    );
}

#[test]
fn interval_zero_styles() {
    assert_eq!(
        format_interval(Interval::default(), IntervalStyle::Postgres),
        "00:00:00"
    );
    assert_eq!(
        format_interval(Interval::default(), IntervalStyle::PostgresVerbose),
        "@ 0 secs"
    );
    assert_eq!(
        format_interval(Interval::default(), IntervalStyle::Iso8601),
        "PT0S"
    );
    assert_eq!(
        format_interval(Interval::default(), IntervalStyle::SqlStandard),
        "0:00:00"
    );
}

#[test]
fn interval_negative_styles() {
    let value = Interval::new(0, -1, -3_600_000_000);
    assert_eq!(format_interval(value, IntervalStyle::Iso8601), "-P1DT1H");
    assert_eq!(
        format_interval(value, IntervalStyle::PostgresVerbose),
        "@ 1 day 1 hour ago"
    );
}

#[test]
fn time_formatting() {
    assert_eq!(
        format_time(Time::from_hms_micro(7, 37, 16, 0).unwrap()),
        "07:37:16"
    );
    assert_eq!(
        format_time(Time::from_hms_micro(7, 37, 16, 500_000).unwrap()),
        "07:37:16.5"
    );
}

#[test]
fn float_shortest_roundtrip_f64() {
    for value in [
        0.1,
        1.0,
        1.5,
        std::f64::consts::PI,
        1e-10,
        1e10,
        0.30000000000000004,
        f64::MIN_POSITIVE,
    ] {
        let text = format_float8(value, 1);
        assert_eq!(text.parse::<f64>().unwrap(), value, "{text}");
    }
}

#[test]
fn float_shortest_roundtrip_f32() {
    for value in [
        0.1f32,
        1.0,
        1.5,
        std::f32::consts::PI,
        1e-10,
        1e10,
        f32::MAX,
    ] {
        let text = format_float4(value, 1);
        assert_eq!(text.parse::<f32>().unwrap(), value, "{text}");
    }
}

#[test]
fn float_extra_float_digits() {
    assert_eq!(format_float8(1.2345678901234567, 0), "1.23456789012346");
    assert_eq!(format_float8(1.2345678901234567, -2), "1.234567890123");
    assert_eq!(format_float4(1.2345678, 0), "1.23457");
    assert_eq!(format_float8(0.1, 1), "0.1");
}

#[test]
fn float_special_values() {
    assert_eq!(format_float8(f64::NAN, 1), "NaN");
    assert_eq!(format_float8(f64::INFINITY, 1), "Infinity");
    assert_eq!(format_float8(f64::NEG_INFINITY, 1), "-Infinity");
    assert_eq!(format_float4(f32::NAN, 0), "NaN");
}

#[test]
fn output_style_date_method() {
    let date = sample_date();
    assert_eq!(
        date.to_text_with(OutputStyle::new(DateStyle::Postgres, DateOrder::Dmy)),
        "Wed 17 Dec 1997"
    );
    assert_eq!(date.to_string(), "1997-12-17");
}

#[test]
fn output_style_timestamp_method() {
    let timestamp = sample_timestamp();
    assert_eq!(
        timestamp.to_text_with(OutputStyle::new(DateStyle::Sql, DateOrder::Mdy)),
        "12/17/1997 07:37:16"
    );
    assert_eq!(timestamp.to_string(), "1997-12-17 07:37:16");
}

#[test]
fn output_style_timestamptz_method() {
    let value = TimestampTz::from_micros(sample_timestamp().micros());
    assert_eq!(
        value.to_text_with(OutputStyle::ISO, &TimeZone::UTC),
        "1997-12-17 07:37:16 +00"
    );
}

#[test]
fn bytea_hex_output() {
    let bytes = [0, 1, 31, 32, 65, 92, 126, 127, 255];
    assert_eq!(
        format_bytea(&bytes, ByteaOutput::Hex),
        "\\x00011f20415c7e7fff"
    );
    assert_eq!(format_bytea(&[], ByteaOutput::Hex), "\\x");
}

#[test]
fn bytea_escape_output() {
    let bytes = [0, 1, 31, 32, 65, 92, 126, 127, 255];
    assert_eq!(
        format_bytea(&bytes, ByteaOutput::Escape),
        r"\000\001\037 A\\~\177\377"
    );
    assert_eq!(format_bytea(&[], ByteaOutput::Escape), "");
}
