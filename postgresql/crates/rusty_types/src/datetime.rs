//! Date, time, timestamp and interval types.
//!
//! All values use PostgreSQL's epoch of 2000-01-01 00:00:00:
//!
//! * [`Date`] stores days since 2000-01-01.
//! * [`Time`] stores microseconds since midnight.
//! * [`Timestamp`] and [`TimestampTz`] store microseconds since
//!   2000-01-01 00:00:00.
//! * [`Interval`] stores months, days, and sub-day microseconds separately,
//!   because a month or a day is not a fixed number of microseconds.
//!
//! Civil-date conversion uses Howard Hinnant's `days_from_civil` /
//! `civil_from_days` algorithms, which are exact for the proleptic Gregorian
//! calendar. Parsing supports years 1 through 9999.
//!
//! Timestamps are timezone-free: `TimestampTz` stores the same UTC instant
//! as `Timestamp` and only differs in its text format (`+00` suffix). No
//! timezone database or offset conversion is applied.

use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;
use crate::timezone::{LocalTimeError, TimeZone};

/// Microseconds in one second.
const MICROS_PER_SECOND: i64 = 1_000_000;

/// Microseconds in one day.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Days between the Unix epoch (1970-01-01) and the PostgreSQL epoch
/// (2000-01-01).
const UNIX_TO_POSTGRES_DAYS: i64 = 10_957;

/// Returns whether `year` is a leap year in the proleptic Gregorian calendar.
fn is_leap_year(year: i64) -> bool {
    (year.rem_euclid(4) == 0 && year.rem_euclid(100) != 0) || year.rem_euclid(400) == 0
}

/// Returns the number of days in `month` of `year`.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Converts a civil date to days since 1970-01-01 (Howard Hinnant's
/// algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let month_shift = if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * (month + month_shift) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Converts days since 1970-01-01 to a civil date (Howard Hinnant's
/// algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = (if days >= 0 { days } else { days - 146_096 }) / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month_shift = if month_prime < 10 { 3 } else { -9 };
    let month = month_prime + month_shift;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// A calendar date, stored as days since 2000-01-01.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);

impl Default for Date {
    fn default() -> Self {
        Self::POSTGRES_EPOCH
    }
}

impl Date {
    /// 1970-01-01, the Unix epoch.
    pub const UNIX_EPOCH: Self = Self(-(UNIX_TO_POSTGRES_DAYS as i32));

    /// 2000-01-01, the PostgreSQL epoch.
    pub const POSTGRES_EPOCH: Self = Self(0);

    /// Creates a date from a day number relative to 2000-01-01.
    pub const fn from_days(days: i32) -> Self {
        Self(days)
    }

    /// Returns the day number relative to 2000-01-01.
    pub const fn days(&self) -> i32 {
        self.0
    }

    /// Creates a date from a civil calendar date.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the year is outside 1..=9999,
    /// the month is outside 1..=12, the day is outside the month, or the day
    /// number does not fit in an `i32`.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Result<Self, TypeError> {
        if !(1..=9999).contains(&year) {
            return Err(TypeError::OutOfRange(format!("year {year}")));
        }
        if !(1..=12).contains(&month) {
            return Err(TypeError::OutOfRange(format!("month {month}")));
        }
        if day == 0 || day > days_in_month(i64::from(year), month) {
            return Err(TypeError::OutOfRange(format!(
                "day {day} of {year:04}-{month:02}"
            )));
        }
        let days = days_from_civil(i64::from(year), month, day) - UNIX_TO_POSTGRES_DAYS;
        i32::try_from(days)
            .map(Self)
            .map_err(|_| TypeError::OutOfRange(format!("date {year:04}-{month:02}-{day:02}")))
    }

    /// Returns the civil calendar date as `(year, month, day)`.
    pub fn to_ymd(&self) -> (i32, u32, u32) {
        let (year, month, day) = civil_from_days(i64::from(self.0) + UNIX_TO_POSTGRES_DAYS);
        (year as i32, month, day)
    }

    /// Returns the number of days since 1970-01-01.
    pub fn days_since_unix_epoch(&self) -> i64 {
        i64::from(self.0) + UNIX_TO_POSTGRES_DAYS
    }

    /// Returns this date shifted by `days`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the result does not fit in an
    /// `i32`.
    pub fn add_days(self, days: i32) -> Result<Self, TypeError> {
        self.0
            .checked_add(days)
            .map(Self)
            .ok_or_else(|| TypeError::OutOfRange(format!("date plus {days} days")))
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = self.to_ymd();
        if year < 0 {
            write!(f, "-{:04}-{month:02}-{day:02}", -year)
        } else {
            write!(f, "{year:04}-{month:02}-{day:02}")
        }
    }
}

impl FromStr for Date {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().split('-');
        let year: i32 = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(|| invalid_date(s))?;
        let month: u32 = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(|| invalid_date(s))?;
        let day: u32 = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(|| invalid_date(s))?;
        if parts.next().is_some() {
            return Err(invalid_date(s));
        }
        Self::from_ymd(year, month, day)
    }
}

/// Builds an invalid-input error for a date.
fn invalid_date(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid date"))
}

/// A time of day, stored as microseconds since midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time(i64);

impl Time {
    /// Midnight (00:00:00).
    pub const MIDNIGHT: Self = Self(0);

    /// Creates a time from microseconds since midnight.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] unless `micros` is in
    /// `0..86_400_000_000`.
    pub fn from_micros(micros: i64) -> Result<Self, TypeError> {
        if !(0..MICROS_PER_DAY).contains(&micros) {
            return Err(TypeError::OutOfRange(format!(
                "{micros} microseconds is not a time of day"
            )));
        }
        Ok(Self(micros))
    }

    /// Creates a time from hour, minute, second, and microsecond fields.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when a field is outside its range
    /// (hours 0..=23, minutes and seconds 0..=59, microseconds 0..=999999).
    pub fn from_hms_micro(
        hour: u32,
        minute: u32,
        second: u32,
        micro: u32,
    ) -> Result<Self, TypeError> {
        if hour > 23 || minute > 59 || second > 59 || micro > 999_999 {
            return Err(TypeError::OutOfRange(format!(
                "{hour:02}:{minute:02}:{second:02}.{micro:06}"
            )));
        }
        let micros = i64::from(hour) * 3_600 * MICROS_PER_SECOND
            + i64::from(minute) * 60 * MICROS_PER_SECOND
            + i64::from(second) * MICROS_PER_SECOND
            + i64::from(micro);
        Ok(Self(micros))
    }

    /// Returns microseconds since midnight.
    pub const fn micros(&self) -> i64 {
        self.0
    }

    /// Returns `(hour, minute, second, microsecond)`.
    pub fn hms_micro(&self) -> (u32, u32, u32, u32) {
        let hour = self.0 / 3_600 / MICROS_PER_SECOND;
        let minute = self.0 / 60 / MICROS_PER_SECOND % 60;
        let second = self.0 / MICROS_PER_SECOND % 60;
        let micro = self.0 % MICROS_PER_SECOND;
        (hour as u32, minute as u32, second as u32, micro as u32)
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (hour, minute, second, micro) = self.hms_micro();
        write!(f, "{hour:02}:{minute:02}:{second:02}")?;
        write_fraction(f, i64::from(micro))
    }
}

impl FromStr for Time {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (hour, minute, second, micro) = parse_time_fields(s)?;
        Self::from_hms_micro(hour, minute, second, micro)
    }
}

/// Parses `HH:MM[:SS[.ffffff]]` into fields, without range validation.
fn parse_time_fields(input: &str) -> Result<(u32, u32, u32, u32), TypeError> {
    let text = input.trim();
    let mut parts = text.split(':');
    let hour = parts
        .next()
        .filter(|part| !part.is_empty())
        .and_then(|part| part.parse::<u32>().ok())
        .ok_or_else(|| invalid_time(input))?;
    let minute = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .ok_or_else(|| invalid_time(input))?;
    let (second, micro) = match parts.next() {
        None => (0, 0),
        Some(part) => {
            let (second, fraction) = match part.split_once('.') {
                Some((second, fraction)) => (second, Some(fraction)),
                None => (part, None),
            };
            let second = second.parse::<u32>().map_err(|_| invalid_time(input))?;
            let micro = match fraction {
                Some(fraction) => parse_fraction(fraction).map_err(|_| invalid_time(input))?,
                None => 0,
            };
            (second, micro)
        }
    };
    if parts.next().is_some() {
        return Err(invalid_time(input));
    }
    Ok((hour, minute, second, micro))
}

/// Parses up to six fractional digits into microseconds, padding with zeros.
fn parse_fraction(fraction: &str) -> Result<u32, TypeError> {
    if fraction.is_empty() || fraction.len() > 6 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_fraction(fraction));
    }
    let mut value: u32 = fraction.parse().map_err(|_| invalid_fraction(fraction))?;
    for _ in fraction.len()..6 {
        value *= 10;
    }
    Ok(value)
}

/// Builds an invalid-input error for a fraction.
fn invalid_fraction(fraction: &str) -> TypeError {
    TypeError::InvalidInput(format!("fraction {fraction:?} must be one to six digits"))
}

/// Builds an invalid-input error for a time.
fn invalid_time(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid time"))
}

/// Writes a microsecond fraction, trimming trailing zeros.
fn write_fraction(f: &mut fmt::Formatter<'_>, micro: i64) -> fmt::Result {
    if micro == 0 {
        return Ok(());
    }
    let mut fraction = format!("{micro:06}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    write!(f, ".{fraction}")
}

/// A timestamp without time zone, stored as microseconds since
/// 2000-01-01 00:00:00.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Default for Timestamp {
    fn default() -> Self {
        Self::POSTGRES_EPOCH
    }
}

impl Timestamp {
    /// 2000-01-01 00:00:00, the PostgreSQL epoch.
    pub const POSTGRES_EPOCH: Self = Self(0);

    /// Creates a timestamp from microseconds since 2000-01-01.
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Returns microseconds since 2000-01-01.
    pub const fn micros(&self) -> i64 {
        self.0
    }

    /// Combines a date and a time of day.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the result does not fit in
    /// an `i64`.
    pub fn from_date_time(date: Date, time: Time) -> Result<Self, TypeError> {
        i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|days| days.checked_add(time.0))
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Returns the date portion.
    pub fn date(&self) -> Date {
        Date(self.0.div_euclid(MICROS_PER_DAY) as i32)
    }

    /// Returns the time-of-day portion.
    pub fn time(&self) -> Time {
        Time(self.0.rem_euclid(MICROS_PER_DAY))
    }

    /// Interprets this wall-clock value in `zone` and returns the UTC instant.
    ///
    /// # Errors
    ///
    /// Returns [`LocalTimeError::Ambiguous`] for a repeated local time and
    /// [`LocalTimeError::Gap`] for a skipped local time.
    pub fn at_time_zone(&self, zone: &TimeZone) -> Result<TimestampTz, LocalTimeError> {
        crate::timezone::timestamp_to_tz(*self, zone)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.date(), self.time())
    }
}

impl FromStr for Timestamp {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_micros(parse_timestamp_micros(s)?))
    }
}

/// Parses `YYYY-MM-DD HH:MM:SS[.ffffff]` (a `T` separator is also accepted).
fn parse_timestamp_micros(input: &str) -> Result<i64, TypeError> {
    let text = input.trim();
    let (date_part, time_part) = text
        .split_once(' ')
        .or_else(|| text.split_once('T'))
        .ok_or_else(|| invalid_timestamp(input))?;
    let date: Date = date_part.parse()?;
    let time: Time = time_part.parse()?;
    i64::from(date.days())
        .checked_mul(MICROS_PER_DAY)
        .and_then(|days| days.checked_add(time.micros()))
        .ok_or_else(|| TypeError::OutOfRange(format!("timestamp {input:?}")))
}

/// Builds an invalid-input error for a timestamp.
fn invalid_timestamp(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid timestamp"))
}

/// A timestamp with time zone, stored as microseconds since
/// 2000-01-01 00:00:00 UTC.
///
/// The value is timezone-free: it holds a UTC instant, and no timezone
/// conversion is performed. The text format appends `+00`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimestampTz(i64);

impl TimestampTz {
    /// 2000-01-01 00:00:00+00, the PostgreSQL epoch.
    pub const POSTGRES_EPOCH: Self = Self(0);

    /// Creates a timestamp with time zone from microseconds since
    /// 2000-01-01 UTC.
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Returns microseconds since 2000-01-01 UTC.
    pub const fn micros(&self) -> i64 {
        self.0
    }

    /// Returns the timezone-free timestamp for the same instant.
    pub const fn as_timestamp(&self) -> Timestamp {
        Timestamp(self.0)
    }

    /// Renders this instant as wall-clock time in `zone`.
    pub fn at_time_zone(&self, zone: &TimeZone) -> Timestamp {
        crate::timezone::tz_to_timestamp(*self, zone)
    }
}

impl fmt::Display for TimestampTz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}+00", self.as_timestamp())
    }
}

impl FromStr for TimestampTz {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        let text = text
            .strip_suffix("+00")
            .or_else(|| text.strip_suffix("+0000"))
            .or_else(|| text.strip_suffix("-00"))
            .or_else(|| text.strip_suffix('Z'))
            .unwrap_or(text);
        Ok(Self::from_micros(parse_timestamp_micros(text)?))
    }
}

/// A time span, stored as months, days, and sub-day microseconds.
///
/// Months and days are kept separate because their lengths vary: a month may
/// be 28 to 31 days, and a day may be 23 to 25 hours across timezone changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Interval {
    /// Whole months (12 months make a year).
    pub months: i32,
    /// Whole days.
    pub days: i32,
    /// Sub-day microseconds.
    pub micros: i64,
}

impl Interval {
    /// Creates an interval from its parts.
    pub const fn new(months: i32, days: i32, micros: i64) -> Self {
        Self {
            months,
            days,
            micros,
        }
    }

    /// Returns `true` when every field is zero.
    pub const fn is_zero(&self) -> bool {
        self.months == 0 && self.days == 0 && self.micros == 0
    }

    /// Parses a PostgreSQL-style interval string.
    ///
    /// Accepted forms are whitespace-separated `<number> <unit>` pairs and a
    /// `HH:MM[:SS[.ffffff]]` time field, for example `1 year 2 mons 3 days
    /// 04:05:06.789`. Units are `year`, `mon`/`month`, `week`, `day`, `hour`,
    /// `minute`, `second`, `millisecond`, and `microsecond`, singular or
    /// plural. A leading `-` negates a time field or a number.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text and
    /// [`TypeError::NumericOverflow`] when the result does not fit.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let tokens: Vec<&str> = input.split_whitespace().collect();
        if tokens.is_empty() {
            return Err(invalid_interval(input));
        }
        let mut months: i64 = 0;
        let mut days: i64 = 0;
        let mut micros: i64 = 0;
        let mut index = 0;
        while index < tokens.len() {
            let token = tokens[index];
            if token.contains(':') {
                micros = micros
                    .checked_add(parse_interval_time(token)?)
                    .ok_or(TypeError::NumericOverflow)?;
                index += 1;
                continue;
            }
            let unit = tokens
                .get(index + 1)
                .ok_or_else(|| invalid_interval(input))?;
            let unit = unit.to_ascii_lowercase();
            let value =
                || -> Result<i64, TypeError> { token.parse().map_err(|_| invalid_interval(input)) };
            match unit.as_str() {
                "year" | "years" | "yr" | "yrs" | "y" => {
                    let value = value()?;
                    months = months
                        .checked_add(value.checked_mul(12).ok_or(TypeError::NumericOverflow)?)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "mon" | "mons" | "month" | "months" => {
                    let value = value()?;
                    months = months
                        .checked_add(value)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "week" | "weeks" | "wk" | "wks" | "w" => {
                    let value = value()?;
                    days = days
                        .checked_add(value.checked_mul(7).ok_or(TypeError::NumericOverflow)?)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "day" | "days" | "d" => {
                    let value = value()?;
                    days = days.checked_add(value).ok_or(TypeError::NumericOverflow)?;
                }
                "hour" | "hours" | "hr" | "hrs" | "h" => {
                    let value = value()?;
                    micros = micros
                        .checked_add(
                            value
                                .checked_mul(3_600 * MICROS_PER_SECOND)
                                .ok_or(TypeError::NumericOverflow)?,
                        )
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "min" | "mins" | "minute" | "minutes" => {
                    let value = value()?;
                    micros = micros
                        .checked_add(
                            value
                                .checked_mul(60 * MICROS_PER_SECOND)
                                .ok_or(TypeError::NumericOverflow)?,
                        )
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "sec" | "secs" | "second" | "seconds" | "s" => {
                    micros = micros
                        .checked_add(parse_seconds_micros(token)?)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" => {
                    let value = value()?;
                    micros = micros
                        .checked_add(value.checked_mul(1_000).ok_or(TypeError::NumericOverflow)?)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                "microsecond" | "microseconds" | "usec" | "usecs" | "us" => {
                    let value = value()?;
                    micros = micros
                        .checked_add(value)
                        .ok_or(TypeError::NumericOverflow)?;
                }
                _ => return Err(invalid_interval(input)),
            }
            index += 2;
        }
        Ok(Self {
            months: i32::try_from(months).map_err(|_| TypeError::NumericOverflow)?,
            days: i32::try_from(days).map_err(|_| TypeError::NumericOverflow)?,
            micros,
        })
    }
}

/// Parses a signed `HH:MM[:SS[.ffffff]]` interval time field.
fn parse_interval_time(input: &str) -> Result<i64, TypeError> {
    let (negative, rest) = match input.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, input.strip_prefix('+').unwrap_or(input)),
    };
    let mut parts = rest.split(':');
    let hours: i64 = parts
        .next()
        .filter(|part| !part.is_empty())
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| invalid_interval(input))?;
    let minutes: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| invalid_interval(input))?;
    let (seconds, micros) = match parts.next() {
        None => (0, 0),
        Some(part) => {
            let (seconds, fraction) = match part.split_once('.') {
                Some((seconds, fraction)) => (seconds, Some(fraction)),
                None => (part, None),
            };
            let seconds: i64 = seconds.parse().map_err(|_| invalid_interval(input))?;
            let micros = match fraction {
                Some(fraction) => i64::from(parse_fraction(fraction)?),
                None => 0,
            };
            (seconds, micros)
        }
    };
    if parts.next().is_some() || minutes > 59 || seconds > 59 {
        return Err(invalid_interval(input));
    }
    let total = hours
        .checked_mul(3_600 * MICROS_PER_SECOND)
        .and_then(|value| value.checked_add(minutes * 60 * MICROS_PER_SECOND))
        .and_then(|value| value.checked_add(seconds * MICROS_PER_SECOND))
        .and_then(|value| value.checked_add(micros))
        .ok_or(TypeError::NumericOverflow)?;
    Ok(if negative { -total } else { total })
}

/// Parses a signed decimal number of seconds into microseconds.
fn parse_seconds_micros(input: &str) -> Result<i64, TypeError> {
    let (negative, rest) = match input.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, input.strip_prefix('+').unwrap_or(input)),
    };
    let (seconds, fraction) = match rest.split_once('.') {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (rest, None),
    };
    let seconds: i64 = seconds.parse().map_err(|_| invalid_interval(input))?;
    let micros = match fraction {
        Some(fraction) => i64::from(parse_fraction(fraction)?),
        None => 0,
    };
    let total = seconds
        .checked_mul(MICROS_PER_SECOND)
        .and_then(|value| value.checked_add(micros))
        .ok_or(TypeError::NumericOverflow)?;
    Ok(if negative { -total } else { total })
}

/// Builds an invalid-input error for an interval.
fn invalid_interval(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid interval"))
}

/// Writes a signed time field, using hours that may exceed 23.
fn write_interval_time(f: &mut fmt::Formatter<'_>, micros: i64) -> fmt::Result {
    let sign = if micros < 0 { "-" } else { "" };
    let absolute = micros.unsigned_abs();
    let hours = absolute / 3_600_000_000;
    let minutes = absolute / 60_000_000 % 60;
    let seconds = absolute / MICROS_PER_SECOND as u64 % 60;
    let fraction = absolute % MICROS_PER_SECOND as u64;
    write!(f, "{sign}{hours:02}:{minutes:02}:{seconds:02}")?;
    write_fraction(f, fraction as i64)
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut wrote = false;
        if self.months != 0 {
            let years = self.months / 12;
            let months = self.months % 12;
            if years != 0 {
                write!(f, "{} year{}", years, plural(years))?;
                wrote = true;
            }
            if months != 0 {
                if wrote {
                    f.write_str(" ")?;
                }
                write!(f, "{} mon{}", months, plural(months))?;
                wrote = true;
            }
        }
        if self.days != 0 {
            if wrote {
                f.write_str(" ")?;
            }
            write!(f, "{} day{}", self.days, plural(self.days))?;
            wrote = true;
        }
        if self.micros != 0 || !wrote {
            if wrote {
                f.write_str(" ")?;
            }
            write_interval_time(f, self.micros)?;
        }
        Ok(())
    }
}

impl FromStr for Interval {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Returns the plural suffix for `value`.
fn plural(value: i32) -> &'static str {
    if value.unsigned_abs() == 1 { "" } else { "s" }
}
