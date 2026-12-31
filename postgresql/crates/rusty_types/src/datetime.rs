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

    /// The infinite future date (`infinity`).
    pub const INFINITY: Self = Self(i32::MAX);

    /// The infinite past date (`-infinity`).
    pub const NEG_INFINITY: Self = Self(i32::MIN);

    /// Creates a date from a day number relative to 2000-01-01.
    pub const fn from_days(days: i32) -> Self {
        Self(days)
    }

    /// Returns the day number relative to 2000-01-01.
    pub const fn days(&self) -> i32 {
        self.0
    }

    /// Returns `false` for `infinity` and `-infinity`.
    pub const fn is_finite(&self) -> bool {
        self.0 != i32::MAX && self.0 != i32::MIN
    }

    /// Parses PostgreSQL's special date spellings, if present.
    fn parse_special(text: &str) -> Option<Self> {
        let lowered = text.to_ascii_lowercase();
        match lowered.as_str() {
            "infinity" | "inf" | "+infinity" | "+inf" => Some(Self::INFINITY),
            "-infinity" | "-inf" => Some(Self::NEG_INFINITY),
            _ => None,
        }
    }

    /// Creates a date from a civil calendar date.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the year is zero, the month is
    /// outside 1..=12, the day is outside the month, or the day number does
    /// not fit in an `i32`.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Result<Self, TypeError> {
        if year == 0 {
            return Err(TypeError::OutOfRange(format!("year {year}")));
        }
        if !(1..=12).contains(&month) {
            return Err(TypeError::OutOfRange(format!("month {month}")));
        }
        let astro_year = if year < 0 {
            i64::from(year) + 1
        } else {
            i64::from(year)
        };
        if day == 0 || day > days_in_month(astro_year, month) {
            return Err(TypeError::OutOfRange(format!(
                "day {day} of {year:04}-{month:02}"
            )));
        }
        let days = days_from_civil(astro_year, month, day) - UNIX_TO_POSTGRES_DAYS;
        i32::try_from(days)
            .map(Self)
            .map_err(|_| TypeError::OutOfRange(format!("date {year:04}-{month:02}-{day:02}")))
    }

    /// Returns the civil calendar date as `(year, month, day)`.
    pub fn to_ymd(&self) -> (i32, u32, u32) {
        if !self.is_finite() {
            return (
                if self.0 == i32::MAX {
                    i32::MAX
                } else {
                    i32::MIN
                },
                1,
                1,
            );
        }
        let (year, month, day) = civil_from_days(i64::from(self.0) + UNIX_TO_POSTGRES_DAYS);
        let pg_year = if year <= 0 { year - 1 } else { year };
        (pg_year as i32, month, day)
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
        if !self.is_finite() {
            return Ok(self);
        }
        let sum = self
            .0
            .checked_add(days)
            .ok_or_else(|| TypeError::OutOfRange(format!("date plus {days} days")))?;
        if sum == i32::MIN || sum == i32::MAX {
            return Err(TypeError::OutOfRange(format!("date plus {days} days")));
        }
        Ok(Self(sum))
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_finite() {
            return f.write_str(if self.0 == i32::MAX {
                "infinity"
            } else {
                "-infinity"
            });
        }
        let (year, month, day) = self.to_ymd();
        if year < 0 {
            write!(f, "{:04}-{month:02}-{day:02} BC", -year)
        } else {
            write!(f, "{year:04}-{month:02}-{day:02}")
        }
    }
}

impl FromStr for Date {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(special) = Self::parse_special(s.trim()) {
            return Ok(special);
        }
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

    /// The largest time value, 24:00:00.
    pub const MAX: Self = Self(MICROS_PER_DAY);

    /// Creates a time from microseconds since midnight.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] unless `micros` is in
    /// `0..=86_400_000_000` (PostgreSQL accepts `24:00:00`).
    pub fn from_micros(micros: i64) -> Result<Self, TypeError> {
        if !(0..=MICROS_PER_DAY).contains(&micros) {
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
    /// (hours 0..=24, minutes and seconds 0..=59, microseconds 0..=999999).
    /// Hour 24 is only valid at exactly 24:00:00.
    pub fn from_hms_micro(
        hour: u32,
        minute: u32,
        second: u32,
        micro: u32,
    ) -> Result<Self, TypeError> {
        let valid_hour = hour < 24 || (hour == 24 && minute == 0 && second == 0 && micro == 0);
        if !valid_hour || minute > 59 || second > 59 || micro > 999_999 {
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

    /// Adds an interval's time component, wrapping around midnight.
    ///
    /// PostgreSQL ignores an interval's month and day fields when adding it to
    /// a `time`, as well as fractional parts below one microsecond.
    pub fn add_interval(self, interval: Interval) -> Self {
        if interval.micros == 0 {
            return self;
        }
        Self((self.0 + interval.micros).rem_euclid(MICROS_PER_DAY))
    }

    /// Subtracts an interval's time component, wrapping around midnight.
    pub fn sub_interval(self, interval: Interval) -> Self {
        if interval.micros == 0 {
            return self;
        }
        Self((self.0 - interval.micros).rem_euclid(MICROS_PER_DAY))
    }

    /// Returns the signed difference between two times as an interval.
    pub fn difference(self, earlier: Self) -> Interval {
        Interval::new(0, 0, self.0 - earlier.0)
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
        if minute > 59 || second > 60 {
            return Err(TypeError::OutOfRange(format!(
                "date/time field value out of range: {s:?}"
            )));
        }
        let total = i64::from(hour) * 3_600 * MICROS_PER_SECOND
            + i64::from(minute) * 60 * MICROS_PER_SECOND
            + i64::from(second) * MICROS_PER_SECOND
            + i64::from(micro);
        Self::from_micros(total).map_err(|_| {
            TypeError::OutOfRange(format!("date/time field value out of range: {s:?}"))
        })
    }
}

/// A time of day with a time-zone offset, stored as a [`Time`] and an offset
/// in seconds east of UTC.
///
/// PostgreSQL's `timetz` ordering compares the local time first and then the
/// offset, with larger eastern offsets sorting first for equal times. The text
/// format is `HH:MM:SS[.ffffff]±HH[:MM[:SS]]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimeTz {
    time: Time,
    offset_seconds: i32,
}

/// Maximum absolute time-zone displacement accepted by PostgreSQL
/// (`15:59:59`).
const MAX_TIMEZONE_SECONDS: i32 = 15 * 3600 + 59 * 60 + 59;

impl TimeTz {
    /// Creates a time with time zone from a [`Time`] and an offset in seconds
    /// east of UTC (`+02:00` is `7200`).
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::TimeZoneOutOfRange`] when the offset exceeds
    /// `±15:59:59`.
    pub fn from_time(time: Time, offset_seconds: i32) -> Result<Self, TypeError> {
        if offset_seconds.abs() > MAX_TIMEZONE_SECONDS {
            return Err(TypeError::TimeZoneOutOfRange(format!(
                "{:02}:{:02}",
                offset_seconds / 3600,
                (offset_seconds.abs() / 60) % 60
            )));
        }
        Ok(Self {
            time,
            offset_seconds,
        })
    }

    /// Creates a time with time zone from a [`Time`] and an offset in seconds
    /// east of UTC.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::TimeZoneOutOfRange`] when the offset is out of
    /// range.
    pub fn new(time: Time, offset_seconds: i32) -> Result<Self, TypeError> {
        Self::from_time(time, offset_seconds)
    }

    /// Creates a time with time zone from microseconds since midnight and an
    /// offset in seconds east of UTC.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] or [`TypeError::TimeZoneOutOfRange`].
    pub fn from_micros(micros: i64, offset_seconds: i32) -> Result<Self, TypeError> {
        Self::from_time(Time::from_micros(micros)?, offset_seconds)
    }

    /// Creates a time with time zone from hour, minute, second, microsecond
    /// and an offset in seconds east of UTC.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] or [`TypeError::TimeZoneOutOfRange`].
    pub fn from_hms_micro(
        hour: u32,
        minute: u32,
        second: u32,
        micro: u32,
        offset_seconds: i32,
    ) -> Result<Self, TypeError> {
        Self::from_time(
            Time::from_hms_micro(hour, minute, second, micro)?,
            offset_seconds,
        )
    }

    /// Returns the local time of day.
    pub const fn time(&self) -> Time {
        self.time
    }

    /// Returns microseconds since midnight (ignoring the offset).
    pub const fn micros(&self) -> i64 {
        self.time.micros()
    }

    /// Returns the offset in seconds east of UTC.
    pub const fn offset_seconds(&self) -> i32 {
        self.offset_seconds
    }

    /// Returns the offset in seconds east of UTC.
    pub const fn offset(&self) -> i32 {
        self.offset_seconds
    }

    /// Returns the time in UTC as microseconds since midnight, wrapped to one
    /// day.
    pub fn utc_micros(&self) -> i64 {
        (self.time.micros() - i64::from(self.offset_seconds) * MICROS_PER_SECOND)
            .rem_euclid(MICROS_PER_DAY)
    }

    /// Adds an interval's time component, preserving the offset.
    pub fn add_interval(self, interval: Interval) -> Self {
        let time = self.time.add_interval(interval);
        Self {
            time,
            offset_seconds: self.offset_seconds,
        }
    }

    /// Subtracts an interval's time component, preserving the offset.
    pub fn sub_interval(self, interval: Interval) -> Self {
        let time = self.time.sub_interval(interval);
        Self {
            time,
            offset_seconds: self.offset_seconds,
        }
    }
}

impl PartialOrd for TimeTz {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimeTz {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.time
            .cmp(&other.time)
            .then_with(|| other.offset_seconds.cmp(&self.offset_seconds))
    }
}

impl fmt::Display for TimeTz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.time)?;
        let sign = if self.offset_seconds < 0 { '-' } else { '+' };
        let absolute = self.offset_seconds.unsigned_abs();
        let hours = absolute / 3600;
        let minutes = (absolute / 60) % 60;
        let seconds = absolute % 60;
        if seconds != 0 {
            write!(f, "{sign}{hours:02}:{minutes:02}:{seconds:02}")
        } else if minutes != 0 {
            write!(f, "{sign}{hours:02}:{minutes:02}")
        } else {
            write!(f, "{sign}{hours:02}")
        }
    }
}

impl FromStr for TimeTz {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        let (time_text, offset) = split_time_offset(text)?;
        let time: Time = time_text.parse()?;
        Self::from_time(time, offset)
    }
}

/// Splits a `timetz` literal into its time text and offset in seconds east of
/// UTC. A missing offset means UTC.
fn split_time_offset(text: &str) -> Result<(&str, i32), TypeError> {
    let sign_index = text.rfind(['+', '-']);
    let (time_text, offset_text) = match sign_index {
        Some(index) => (&text[..index], Some(&text[index..])),
        None => {
            if let Some(stripped) = text.strip_suffix('Z').or_else(|| text.strip_suffix('z')) {
                (stripped, Some("+00"))
            } else {
                (text, None)
            }
        }
    };
    let offset = match offset_text {
        None => 0,
        Some(offset_text) => parse_offset(offset_text, text)?,
    };
    Ok((time_text, offset))
}

/// Parses a signed offset (`+HH`, `-HH:MM`, `+HH:MM:SS`, `+HHMM`).
fn parse_offset(offset_text: &str, full_input: &str) -> Result<i32, TypeError> {
    let bytes = offset_text.as_bytes();
    if bytes.is_empty() {
        return Err(TypeError::InvalidInput(format!(
            "{full_input:?} is not a valid time with time zone"
        )));
    }
    let negative = match bytes[0] {
        b'+' => false,
        b'-' => true,
        _ => {
            return Err(TypeError::InvalidInput(format!(
                "{full_input:?} is not a valid time with time zone"
            )));
        }
    };
    let rest = &offset_text[1..];
    let parts: Vec<&str> = if rest.contains(':') {
        rest.split(':').collect()
    } else if rest.len() == 2 {
        vec![rest]
    } else if rest.len() == 4 {
        vec![&rest[..2], &rest[2..]]
    } else if rest.len() == 6 {
        vec![&rest[..2], &rest[2..4], &rest[4..]]
    } else {
        vec![rest]
    };
    if parts.is_empty() || parts.len() > 3 {
        return Err(TypeError::TimeZoneOutOfRange(full_input.to_owned()));
    }
    let parse_part = |part: Option<&&str>| -> Result<i32, TypeError> {
        match part {
            None => Ok(0),
            Some(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => value
                .parse::<i32>()
                .map_err(|_| TypeError::TimeZoneOutOfRange(full_input.to_owned())),
            Some(_) => Err(TypeError::TimeZoneOutOfRange(full_input.to_owned())),
        }
    };
    let hours = parse_part(parts.first())?;
    let minutes = parse_part(parts.get(1))?;
    let seconds = parse_part(parts.get(2))?;
    if minutes > 59 || seconds > 59 {
        return Err(TypeError::TimeZoneOutOfRange(full_input.to_owned()));
    }
    let total = hours
        .checked_mul(3600)
        .and_then(|value| value.checked_add(minutes * 60))
        .and_then(|value| value.checked_add(seconds))
        .ok_or_else(|| TypeError::TimeZoneOutOfRange(full_input.to_owned()))?;
    if total > MAX_TIMEZONE_SECONDS {
        return Err(TypeError::TimeZoneOutOfRange(full_input.to_owned()));
    }
    Ok(if negative { -total } else { total })
}

/// Parses `HH:MM[:SS[.ffffff]]`, `HHMM` or `HHMMSS` into fields, without
/// range validation.
fn parse_time_fields(input: &str) -> Result<(u32, u32, u32, u32), TypeError> {
    let text = input.trim();
    if !text.contains(':') {
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid_time(input));
        }
        let (hour, rest) = match text.len() {
            4 => (&text[..2], &text[2..]),
            6 => (&text[..2], &text[2..]),
            _ => return Err(invalid_time(input)),
        };
        let hour: u32 = hour.parse().map_err(|_| invalid_time(input))?;
        if rest.len() == 2 {
            let minute: u32 = rest.parse().map_err(|_| invalid_time(input))?;
            return Ok((hour, minute, 0, 0));
        }
        let minute: u32 = rest[..2].parse().map_err(|_| invalid_time(input))?;
        let second: u32 = rest[2..4].parse().map_err(|_| invalid_time(input))?;
        return Ok((hour, minute, second, 0));
    }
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

/// Parses fractional digits into microseconds, padding or rounding to six
/// digits.
fn parse_fraction(fraction: &str) -> Result<u32, TypeError> {
    if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_fraction(fraction));
    }
    let digits: Vec<u8> = fraction.bytes().collect();
    let mut value: u32 = 0;
    for index in 0..6 {
        let digit = digits.get(index).map_or(0, |byte| byte - b'0');
        value = value * 10 + u32::from(digit);
    }
    if digits.get(6).is_some_and(|digit| *digit >= b'5') {
        value += 1;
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

    /// The infinite future timestamp (`infinity`).
    pub const INFINITY: Self = Self(i64::MAX);

    /// The infinite past timestamp (`-infinity`).
    pub const NEG_INFINITY: Self = Self(i64::MIN);

    /// Creates a timestamp from microseconds since 2000-01-01.
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Returns microseconds since 2000-01-01.
    pub const fn micros(&self) -> i64 {
        self.0
    }

    /// Returns `false` for `infinity` and `-infinity`.
    pub const fn is_finite(&self) -> bool {
        self.0 != i64::MAX && self.0 != i64::MIN
    }

    /// Combines a date and a time of day.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the result does not fit in
    /// an `i64`.
    pub fn from_date_time(date: Date, time: Time) -> Result<Self, TypeError> {
        if !date.is_finite() {
            return Ok(Self(if date.days() == i32::MAX {
                i64::MAX
            } else {
                i64::MIN
            }));
        }
        i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|days| days.checked_add(time.0))
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Returns the date portion.
    pub fn date(&self) -> Date {
        if !self.is_finite() {
            return if self.0 == i64::MAX {
                Date::INFINITY
            } else {
                Date::NEG_INFINITY
            };
        }
        Date(self.0.div_euclid(MICROS_PER_DAY) as i32)
    }

    /// Returns the time-of-day portion.
    pub fn time(&self) -> Time {
        if !self.is_finite() {
            return Time::MIDNIGHT;
        }
        Time(self.0.rem_euclid(MICROS_PER_DAY))
    }

    /// Interprets this wall-clock value in `zone` and returns the UTC instant.
    ///
    /// # Errors
    ///
    /// Returns [`LocalTimeError::Ambiguous`] for a repeated local time and
    /// [`LocalTimeError::Gap`] for a skipped local time.
    pub fn at_time_zone(&self, zone: &TimeZone) -> Result<TimestampTz, LocalTimeError> {
        if !self.is_finite() {
            return Ok(TimestampTz(self.0));
        }
        crate::timezone::timestamp_to_tz(*self, zone)
    }

    /// Adds an interval, handling infinite endpoints.
    pub fn add_interval(self, interval: Interval) -> Result<Self, TypeError> {
        if !self.is_finite() {
            return Ok(self);
        }
        if !interval.is_finite() {
            return Ok(if interval.is_positive_infinity() {
                Self::INFINITY
            } else {
                Self::NEG_INFINITY
            });
        }
        add_months_days_micros(self, interval.months, interval.days, interval.micros)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_finite() {
            return f.write_str(if self.0 == i64::MAX {
                "infinity"
            } else {
                "-infinity"
            });
        }
        write!(f, "{} {}", self.date(), self.time())
    }
}

impl FromStr for Timestamp {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "infinity" | "inf" | "+infinity" | "+inf" => return Ok(Self::INFINITY),
            "-infinity" | "-inf" => return Ok(Self::NEG_INFINITY),
            _ => {}
        }
        Ok(Self::from_micros(parse_timestamp_micros(s)?))
    }
}

/// Adds a calendar interval to a finite timestamp.
fn add_months_days_micros(
    timestamp: Timestamp,
    months: i32,
    days: i32,
    micros: i64,
) -> Result<Timestamp, TypeError> {
    let (year, month, day) = timestamp.date().to_ymd();
    let total_months = i64::from(year)
        .checked_mul(12)
        .and_then(|value| value.checked_add(i64::from(month) - 1))
        .and_then(|value| value.checked_add(i64::from(months)))
        .ok_or(TypeError::NumericOverflow)?;
    let mut new_year =
        i32::try_from(total_months.div_euclid(12)).map_err(|_| TypeError::NumericOverflow)?;
    let new_month =
        u32::try_from(total_months.rem_euclid(12) + 1).map_err(|_| TypeError::NumericOverflow)?;
    if year < 0 && new_year >= 0 {
        new_year = new_year.checked_add(1).ok_or(TypeError::NumericOverflow)?;
    } else if year > 0 && new_year <= 0 {
        new_year = new_year.checked_sub(1).ok_or(TypeError::NumericOverflow)?;
    }
    if new_year == 0 {
        return Err(TypeError::OutOfRange("timestamp out of range".into()));
    }
    let new_day = day.min(days_in_month(i64::from(new_year), new_month));
    let date = Date::from_ymd(new_year, new_month, new_day)?;
    let base = Timestamp::from_date_time(date, timestamp.time())?;
    let shifted = base
        .micros()
        .checked_add(
            i64::from(days)
                .checked_mul(MICROS_PER_DAY)
                .ok_or(TypeError::NumericOverflow)?,
        )
        .and_then(|value| value.checked_add(micros))
        .ok_or(TypeError::NumericOverflow)?;
    Ok(Timestamp::from_micros(shifted))
}

/// Parses `YYYY-MM-DD HH:MM:SS[.ffffff]` (a `T` separator is also accepted).
/// A date without a time part denotes midnight.
fn parse_timestamp_micros(input: &str) -> Result<i64, TypeError> {
    let text = input.trim();
    let (date_part, time_part) = match text.split_once(' ').or_else(|| text.split_once('T')) {
        Some(parts) => parts,
        None => (text, "00:00:00"),
    };
    let date: Date = date_part.parse()?;
    let time: Time = time_part.parse()?;
    i64::from(date.days())
        .checked_mul(MICROS_PER_DAY)
        .and_then(|days| days.checked_add(time.micros()))
        .ok_or_else(|| TypeError::OutOfRange(format!("timestamp {input:?}")))
}

/// A timestamp with time zone, stored as microseconds since
/// 2000-01-01 00:00:00 UTC.
///
/// The value is timezone-free: it holds a UTC instant, and no timezone
/// conversion is performed. The text format appends `+00`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimestampTz(i64);

impl Default for TimestampTz {
    fn default() -> Self {
        Self::POSTGRES_EPOCH
    }
}

impl TimestampTz {
    /// 2000-01-01 00:00:00+00, the PostgreSQL epoch.
    pub const POSTGRES_EPOCH: Self = Self(0);

    /// The infinite future timestamp with time zone (`infinity`).
    pub const INFINITY: Self = Self(i64::MAX);

    /// The infinite past timestamp with time zone (`-infinity`).
    pub const NEG_INFINITY: Self = Self(i64::MIN);

    /// Creates a timestamp with time zone from microseconds since
    /// 2000-01-01 UTC.
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Returns microseconds since 2000-01-01 UTC.
    pub const fn micros(&self) -> i64 {
        self.0
    }

    /// Returns `false` for `infinity` and `-infinity`.
    pub const fn is_finite(&self) -> bool {
        self.0 != i64::MAX && self.0 != i64::MIN
    }

    /// Returns the timezone-free timestamp for the same instant.
    pub const fn as_timestamp(&self) -> Timestamp {
        Timestamp(self.0)
    }

    /// Renders this instant as wall-clock time in `zone`.
    pub fn at_time_zone(&self, zone: &TimeZone) -> Timestamp {
        if !self.is_finite() {
            return self.as_timestamp();
        }
        crate::timezone::tz_to_timestamp(*self, zone)
    }
}

impl fmt::Display for TimestampTz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_finite() {
            return f.write_str(if self.0 == i64::MAX {
                "infinity"
            } else {
                "-infinity"
            });
        }
        write!(f, "{}+00", self.as_timestamp())
    }
}

impl FromStr for TimestampTz {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        match text.to_ascii_lowercase().as_str() {
            "infinity" | "inf" | "+infinity" | "+inf" => return Ok(Self::INFINITY),
            "-infinity" | "-inf" => return Ok(Self::NEG_INFINITY),
            _ => {}
        }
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
    /// The infinite interval (`infinity`).
    pub const INFINITY: Self = Self {
        months: i32::MAX,
        days: i32::MAX,
        micros: i64::MAX,
    };

    /// The negative infinite interval (`-infinity`).
    pub const NEG_INFINITY: Self = Self {
        months: i32::MIN,
        days: i32::MIN,
        micros: i64::MIN,
    };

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

    /// Returns `false` for `infinity` and `-infinity`.
    pub const fn is_finite(&self) -> bool {
        !(self.months == i32::MAX && self.days == i32::MAX && self.micros == i64::MAX)
            && !(self.months == i32::MIN && self.days == i32::MIN && self.micros == i64::MIN)
    }

    /// Returns `true` for positive infinity.
    pub const fn is_positive_infinity(&self) -> bool {
        self.months == i32::MAX && self.days == i32::MAX && self.micros == i64::MAX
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
        match input.trim().to_ascii_lowercase().as_str() {
            "infinity" | "inf" | "+infinity" | "+inf" => return Ok(Self::INFINITY),
            "-infinity" | "-inf" => return Ok(Self::NEG_INFINITY),
            _ => {}
        }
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
        if !self.is_finite() {
            return f.write_str(if self.is_positive_infinity() {
                "infinity"
            } else {
                "-infinity"
            });
        }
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
