//! Output formatting settings and helpers.
//!
//! This module provides date/time output styles, interval styles, time zone
//! display, float output precision, and bytea rendering.

use crate::datetime::{Date, Interval, Time, Timestamp, TimestampTz};

pub use crate::timezone::TimeZone;

/// Seconds between 1970-01-01 and 2000-01-01.
const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;

/// Date output style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateStyle {
    /// `YYYY-MM-DD`.
    #[default]
    Iso,
    /// Slash-separated with the configured field order.
    Sql,
    /// PostgreSQL's traditional `Wed Dec 17 1997` style.
    Postgres,
    /// German `17.12.1997` style.
    German,
}

/// Field order used by SQL and Postgres date styles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DateOrder {
    /// Month, day, year.
    #[default]
    Mdy,
    /// Day, month, year.
    Dmy,
    /// Year, month, day.
    Ymd,
}

/// Combined date/time output style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OutputStyle {
    /// Date style.
    pub date_style: DateStyle,
    /// Field order for SQL and Postgres styles.
    pub date_order: DateOrder,
}

impl OutputStyle {
    /// ISO date style with month-day-year ordering.
    pub const ISO: Self = Self {
        date_style: DateStyle::Iso,
        date_order: DateOrder::Mdy,
    };

    /// Creates a combined style.
    pub const fn new(date_style: DateStyle, date_order: DateOrder) -> Self {
        Self {
            date_style,
            date_order,
        }
    }
}

impl Date {
    /// Renders this date with an explicit output style.
    pub fn to_text_with(&self, style: OutputStyle) -> String {
        format_date(*self, style.date_style, style.date_order)
    }
}

impl Timestamp {
    /// Renders this timestamp with an explicit output style.
    pub fn to_text_with(&self, style: OutputStyle) -> String {
        format_timestamp(*self, style.date_style, style.date_order)
    }
}

impl TimestampTz {
    /// Renders this timestamp with an explicit output style and zone.
    pub fn to_text_with(&self, style: OutputStyle, zone: &TimeZone) -> String {
        format_timestamp_tz(*self, style.date_style, style.date_order, zone.clone())
    }
}

/// Interval output style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IntervalStyle {
    /// PostgreSQL's default style.
    #[default]
    Postgres,
    /// PostgreSQL's verbose style with `@` and unit names.
    PostgresVerbose,
    /// ISO 8601 duration.
    Iso8601,
    /// SQL standard style.
    SqlStandard,
}

/// Bytea output format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ByteaOutput {
    /// Hexadecimal with a `\x` prefix.
    #[default]
    Hex,
    /// PostgreSQL's escape format with octal escapes.
    Escape,
}

/// Formats a date using the requested style and field order.
pub fn format_date(value: Date, style: DateStyle, order: DateOrder) -> String {
    let (year, month, day) = value.to_ymd();
    match style {
        DateStyle::Iso => format!("{year:04}-{month:02}-{day:02}"),
        DateStyle::Sql => match order {
            DateOrder::Mdy => format!("{month:02}/{day:02}/{year:04}"),
            DateOrder::Dmy => format!("{day:02}/{month:02}/{year:04}"),
            DateOrder::Ymd => format!("{year:04}/{month:02}/{day:02}"),
        },
        DateStyle::Postgres => {
            let weekday = weekday_name(value);
            let month = month_name(month);
            match order {
                DateOrder::Mdy => format!("{weekday} {month} {day:02} {year:04}"),
                DateOrder::Dmy => format!("{weekday} {day:02} {month} {year:04}"),
                DateOrder::Ymd => format!("{weekday} {year:04} {month} {day:02}"),
            }
        }
        DateStyle::German => format!("{day:02}.{month:02}.{year:04}"),
    }
}

/// Formats a time of day.
pub fn format_time(value: Time) -> String {
    value.to_string()
}

/// Formats a timestamp without time zone.
pub fn format_timestamp(value: Timestamp, style: DateStyle, order: DateOrder) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let date = format_date(value.date(), style, order);
    let time = format_time(value.time());
    match style {
        DateStyle::Postgres => {
            let (year, _, _) = value.date().to_ymd();
            let weekday = weekday_name(value.date());
            let (_, month, day) = value.date().to_ymd();
            let month = month_name(month);
            match order {
                DateOrder::Mdy => format!("{weekday} {month} {day:02} {time} {year:04}"),
                DateOrder::Dmy => format!("{weekday} {day:02} {month} {time} {year:04}"),
                DateOrder::Ymd => format!("{weekday} {year:04} {month} {day:02} {time}"),
            }
        }
        _ => format!("{date} {time}"),
    }
}

/// Formats a timestamp with time zone, appending the zone abbreviation or
/// fixed offset at that instant.
pub fn format_timestamp_tz(
    value: TimestampTz,
    style: DateStyle,
    order: DateOrder,
    zone: TimeZone,
) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let epoch_seconds = value.micros().div_euclid(1_000_000) + POSTGRES_EPOCH_UNIX_SECONDS;
    format!(
        "{} {}",
        format_timestamp(value.as_timestamp(), style, order),
        zone.abbreviation_at(epoch_seconds)
    )
}

/// Formats an interval.
pub fn format_interval(value: Interval, style: IntervalStyle) -> String {
    if !value.is_finite() {
        return if value.is_positive_infinity() {
            "infinity".to_owned()
        } else {
            "-infinity".to_owned()
        };
    }
    match style {
        IntervalStyle::Postgres => value.to_string(),
        IntervalStyle::PostgresVerbose => format_interval_verbose(value),
        IntervalStyle::Iso8601 => format_interval_iso(value),
        IntervalStyle::SqlStandard => format_interval_sql(value),
    }
}

/// Formats bytes as bytea text.
pub fn format_bytea(bytes: &[u8], output: ByteaOutput) -> String {
    match output {
        ByteaOutput::Hex => {
            let mut text = String::from("\\x");
            for byte in bytes {
                text.push_str(&format!("{byte:02x}"));
            }
            text
        }
        ByteaOutput::Escape => {
            let mut text = String::new();
            for byte in bytes {
                match *byte {
                    b'\\' => text.push_str("\\\\"),
                    0x20..=0x7e => text.push(char::from(*byte)),
                    byte => text.push_str(&format!("\\{byte:03o}")),
                }
            }
            text
        }
    }
}

/// Formats a float4 with PostgreSQL's `extra_float_digits` behavior.
///
/// Positive values use the shortest round-trip representation. Zero or
/// negative values use at most `6 + extra` significant digits.
pub fn format_float4(value: f32, extra_float_digits: i32) -> String {
    if !value.is_finite() {
        return format_special_float(f64::from(value));
    }
    if extra_float_digits > 0 {
        value.to_string()
    } else {
        let digits = (6 + extra_float_digits).max(1) as usize;
        format_significant(f64::from(value), digits)
    }
}

/// Formats a float8 with PostgreSQL's `extra_float_digits` behavior.
///
/// Positive values use the shortest round-trip representation. Zero or
/// negative values use at most `15 + extra` significant digits.
pub fn format_float8(value: f64, extra_float_digits: i32) -> String {
    if !value.is_finite() {
        return format_special_float(value);
    }
    if extra_float_digits > 0 {
        value.to_string()
    } else {
        let digits = (15 + extra_float_digits).max(1) as usize;
        format_significant(value, digits)
    }
}

/// Formats NaN and infinities like PostgreSQL.
fn format_special_float(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_sign_negative() {
        "-Infinity".to_owned()
    } else {
        "Infinity".to_owned()
    }
}

/// Formats `value` with at most `digits` significant digits.
fn format_significant(value: f64, digits: usize) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let scientific = format!("{:.*e}", digits.saturating_sub(1), value);
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let digit_text: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let point = exponent + 1;
    let mut plain = String::new();
    if negative {
        plain.push('-');
    }
    if point <= 0 {
        plain.push_str("0.");
        plain.push_str(&"0".repeat((-point) as usize));
        plain.push_str(&digit_text);
    } else if point as usize >= digit_text.len() {
        plain.push_str(&digit_text);
        plain.push_str(&"0".repeat(point as usize - digit_text.len()));
    } else {
        let point = point as usize;
        plain.push_str(&digit_text[..point]);
        plain.push('.');
        plain.push_str(&digit_text[point..]);
    }
    if plain.contains('.') {
        while plain.ends_with('0') {
            plain.pop();
        }
        if plain.ends_with('.') {
            plain.pop();
        }
    }
    plain
}

/// Returns the three-letter weekday name.
fn weekday_name(value: Date) -> &'static str {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let index = (i64::from(value.days()) + 6).rem_euclid(7) as usize;
    NAMES[index]
}

/// Returns the three-letter month name.
fn month_name(month: u32) -> &'static str {
    const NAMES: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    NAMES[month.saturating_sub(1) as usize % 12]
}

/// Formats the verbose interval style.
fn format_interval_verbose(value: Interval) -> String {
    let negative = value.months < 0 || value.days < 0 || value.micros < 0;
    let months = i64::from(value.months).unsigned_abs();
    let days = i64::from(value.days).unsigned_abs();
    let micros = value.micros.unsigned_abs();
    let years = months / 12;
    let months = months % 12;
    let hours = micros / 3_600_000_000;
    let minutes = micros / 60_000_000 % 60;
    let seconds = micros / 1_000_000 % 60;
    let fraction = micros % 1_000_000;
    let mut parts = Vec::new();
    push_unit(&mut parts, years, "year");
    push_unit(&mut parts, months, "mon");
    push_unit(&mut parts, days, "day");
    push_unit(&mut parts, hours, "hour");
    push_unit(&mut parts, minutes, "min");
    if seconds != 0 || fraction != 0 || parts.is_empty() {
        parts.push(format!("{}{}", seconds, format_fraction(fraction)));
        let last = parts.last_mut().expect("just pushed");
        last.push_str(if seconds == 1 && fraction == 0 {
            " sec"
        } else {
            " secs"
        });
    }
    let mut text = format!("@ {}", parts.join(" "));
    if negative {
        text.push_str(" ago");
    }
    text
}

/// Pushes `"{count} {unit}"` when `count` is nonzero.
fn push_unit(parts: &mut Vec<String>, count: u64, unit: &str) {
    if count != 0 {
        parts.push(format!(
            "{count} {unit}{}",
            if count == 1 { "" } else { "s" }
        ));
    }
}

/// Formats an ISO 8601 duration.
fn format_interval_iso(value: Interval) -> String {
    let negative = value.months < 0 || value.days < 0 || value.micros < 0;
    let months = i64::from(value.months).unsigned_abs();
    let days = i64::from(value.days).unsigned_abs();
    let micros = value.micros.unsigned_abs();
    let years = months / 12;
    let months = months % 12;
    let hours = micros / 3_600_000_000;
    let minutes = micros / 60_000_000 % 60;
    let seconds = micros / 1_000_000 % 60;
    let fraction = micros % 1_000_000;
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    text.push('P');
    if years != 0 {
        text.push_str(&format!("{years}Y"));
    }
    if months != 0 {
        text.push_str(&format!("{months}M"));
    }
    if days != 0 {
        text.push_str(&format!("{days}D"));
    }
    if hours != 0 || minutes != 0 || seconds != 0 || fraction != 0 {
        text.push('T');
        if hours != 0 {
            text.push_str(&format!("{hours}H"));
        }
        if minutes != 0 {
            text.push_str(&format!("{minutes}M"));
        }
        if seconds != 0 || fraction != 0 {
            text.push_str(&format!("{seconds}{}S", format_fraction(fraction)));
        }
    }
    if text == "P" || text == "-P" {
        text.push_str("T0S");
    }
    text
}

/// Formats the SQL standard interval style.
fn format_interval_sql(value: Interval) -> String {
    let negative = value.months < 0 || value.days < 0 || value.micros < 0;
    let months = i64::from(value.months).unsigned_abs();
    let days = i64::from(value.days).unsigned_abs();
    let micros = value.micros.unsigned_abs();
    let years = months / 12;
    let months = months % 12;
    let hours = micros / 3_600_000_000;
    let minutes = micros / 60_000_000 % 60;
    let seconds = micros / 1_000_000 % 60;
    let fraction = micros % 1_000_000;
    let time = format!(
        "{hours}:{minutes:02}:{seconds:02}{}",
        format_fraction(fraction)
    );
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    if months != 0 || years != 0 {
        text.push_str(&format!("{years}-{months} "));
    }
    if days != 0 || !text.is_empty() {
        text.push_str(&format!("{days} "));
    }
    text.push_str(&time);
    text
}

/// Formats a microsecond fraction with trailing zeros removed.
fn format_fraction(micros: u64) -> String {
    if micros == 0 {
        return String::new();
    }
    let mut text = format!(".{micros:06}");
    while text.ends_with('0') {
        text.pop();
    }
    text
}
