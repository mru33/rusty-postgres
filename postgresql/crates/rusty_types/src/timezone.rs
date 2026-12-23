//! Time zone support backed by TZif files.
//!
//! [`TzifZone`] parses RFC 8536 version 1, 2, and 3 files, including transition
//! times, local time types, abbreviations, DST flags, and the POSIX TZ footer.
//! Leap-second records are skipped.
//!
//! [`TimeZoneDatabase`] resolves zone names case-sensitively from a
//! configurable root (default `/usr/share/zoneinfo`) with a bounded cache.
//! [`crate::embedded_tz::EMBEDDED_ZONES`] provides a small set of embedded
//! zones for tests and offline use.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::datetime::{Date, Timestamp, TimestampTz};
use crate::embedded_tz::EMBEDDED_ZONES;

/// Default zone information root.
pub const DEFAULT_ZONEINFO_ROOT: &str = "/usr/share/zoneinfo";

/// Seconds between 1970-01-01 and 2000-01-01.
const POSTGRES_EPOCH_SECONDS: i64 = 946_684_800;

/// Microseconds between 1970-01-01 and 2000-01-01.
const POSTGRES_EPOCH_MICROS: i64 = POSTGRES_EPOCH_SECONDS * 1_000_000;

/// An error from zone parsing, lookup, or time conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimeZoneError {
    /// The named zone was not present in the configured root.
    ZoneNotFound {
        /// Requested zone name.
        name: String,
        /// Root or source searched.
        root: String,
    },
    /// A zone file could not be read.
    Io {
        /// File path.
        path: String,
        /// Operating-system message.
        message: String,
    },
    /// A TZif file was malformed.
    InvalidTzif(String),
    /// A fixed-offset setting was malformed.
    InvalidOffset(String),
}

impl fmt::Display for TimeZoneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZoneNotFound { name, root } => {
                write!(f, "time zone {name:?} not found under {root}")
            }
            Self::Io { path, message } => write!(f, "cannot read time zone file {path}: {message}"),
            Self::InvalidTzif(message) => write!(f, "invalid TZif data: {message}"),
            Self::InvalidOffset(text) => write!(f, "invalid time zone offset {text:?}"),
        }
    }
}

impl Error for TimeZoneError {}

/// An error converting between local wall time and UTC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalTimeError {
    /// The local time occurs twice; both UTC instants are provided.
    Ambiguous {
        /// Earlier UTC instant.
        earlier: i64,
        /// Later UTC instant.
        later: i64,
    },
    /// The local time does not exist because clocks moved forward.
    Gap {
        /// Offset before the transition.
        before_offset: i32,
        /// Offset after the transition.
        after_offset: i32,
    },
    /// The value was outside the representable range.
    OutOfRange,
}

impl fmt::Display for LocalTimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ambiguous { earlier, later } => {
                write!(f, "local time is ambiguous ({} or {})", earlier, later)
            }
            Self::Gap {
                before_offset,
                after_offset,
            } => write!(
                f,
                "local time does not exist (offset changed from {before_offset} to {after_offset})"
            ),
            Self::OutOfRange => f.write_str("local time is out of range"),
        }
    }
}

impl Error for LocalTimeError {}

/// One local time type from a TZif file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalTimeType {
    /// UTC offset in seconds east.
    pub offset: i32,
    /// Whether daylight saving time is in effect.
    pub is_dst: bool,
    /// Abbreviation such as `EST` or `CET`.
    pub abbreviation: String,
}

/// A parsed TZif zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TzifZone {
    version: u8,
    transitions: Vec<i64>,
    transition_types: Vec<usize>,
    types: Vec<LocalTimeType>,
    footer: Option<String>,
    posix: Option<PosixTz>,
}

impl TzifZone {
    /// Parses TZif bytes.
    ///
    /// # Errors
    ///
    /// Returns [`TimeZoneError::InvalidTzif`] for truncated or inconsistent
    /// data.
    pub fn parse(bytes: &[u8]) -> Result<Self, TimeZoneError> {
        let (version, counts) = parse_header(bytes, 0)?;
        let (data_start, time_size) = if version >= 2 {
            let first_size = block_size(&counts, 4)?;
            let second_header = 44usize
                .checked_add(first_size)
                .ok_or_else(|| invalid_tzif("data block size overflow"))?;
            let (second_version, second_counts) = parse_header(bytes, second_header)?;
            if second_version < 2 {
                return Err(invalid_tzif("missing 64-bit data block"));
            }
            (second_header + 44, (8, second_counts))
        } else {
            (44, (4, counts))
        };
        let (time_size, counts) = time_size;
        let block = parse_block(bytes, data_start, &counts, time_size)?;
        let footer = if version >= 2 {
            let rest = &bytes[block.end..];
            if rest.is_empty() {
                None
            } else if rest.starts_with(b"\n") && rest.ends_with(b"\n") && rest.len() >= 2 {
                let text = std::str::from_utf8(&rest[1..rest.len() - 1])
                    .map_err(|_| invalid_tzif("footer is not valid UTF-8"))?;
                Some(text.to_owned())
            } else {
                return Err(invalid_tzif("malformed POSIX TZ footer"));
            }
        } else {
            None
        };
        let posix = footer.as_deref().and_then(parse_posix_tz);
        Ok(Self {
            version,
            transitions: block.transitions,
            transition_types: block.transition_types,
            types: block.types,
            footer,
            posix,
        })
    }

    /// Returns the TZif version (`1`, `2`, or `3`).
    pub const fn version(&self) -> u8 {
        self.version
    }

    /// Returns the transition times in Unix seconds.
    pub fn transitions(&self) -> &[i64] {
        &self.transitions
    }

    /// Returns the local time types.
    pub fn types(&self) -> &[LocalTimeType] {
        &self.types
    }

    /// Returns the POSIX TZ footer string, if present.
    pub fn posix_tz(&self) -> Option<&str> {
        self.footer.as_deref()
    }

    /// Returns the UTC offset in seconds at `epoch_seconds`.
    pub fn utc_offset_at(&self, epoch_seconds: i64) -> i32 {
        if let Some(posix) = &self.posix {
            if self.transitions.is_empty()
                || self
                    .transitions
                    .last()
                    .is_some_and(|last| epoch_seconds > *last)
            {
                return posix.offset_at(epoch_seconds);
            }
        }
        self.types[self.type_index_at(epoch_seconds)].offset
    }

    /// Returns the abbreviation at `epoch_seconds`.
    pub fn abbreviation_at(&self, epoch_seconds: i64) -> &str {
        if let Some(posix) = &self.posix {
            if self.transitions.is_empty()
                || self
                    .transitions
                    .last()
                    .is_some_and(|last| epoch_seconds > *last)
            {
                return posix.abbreviation_at(epoch_seconds);
            }
        }
        &self.types[self.type_index_at(epoch_seconds)].abbreviation
    }

    /// Returns whether daylight saving time is in effect at `epoch_seconds`.
    pub fn is_dst_at(&self, epoch_seconds: i64) -> bool {
        if let Some(posix) = &self.posix {
            if self.transitions.is_empty()
                || self
                    .transitions
                    .last()
                    .is_some_and(|last| epoch_seconds > *last)
            {
                return posix.is_dst_at(epoch_seconds);
            }
        }
        self.types[self.type_index_at(epoch_seconds)].is_dst
    }

    /// Returns the local time type index at `epoch_seconds`.
    fn type_index_at(&self, epoch_seconds: i64) -> usize {
        let position = self
            .transitions
            .partition_point(|time| *time <= epoch_seconds);
        if position == 0 {
            0
        } else {
            self.transition_types[position - 1]
        }
    }
}

/// Byte counts from a TZif header.
struct Counts {
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

/// Parses a TZif header at `offset`.
fn parse_header(bytes: &[u8], offset: usize) -> Result<(u8, Counts), TimeZoneError> {
    let header = bytes
        .get(offset..offset + 44)
        .ok_or_else(|| invalid_tzif("truncated header"))?;
    if &header[..4] != b"TZif" {
        return Err(invalid_tzif("missing TZif magic"));
    }
    let version = match header[4] {
        0 => 1,
        b'2' => 2,
        b'3' => 3,
        other => {
            return Err(invalid_tzif(format!(
                "unsupported TZif version {}",
                char::from(other)
            )));
        }
    };
    let counts = Counts {
        isutcnt: read_u32(header, 20)? as usize,
        isstdcnt: read_u32(header, 24)? as usize,
        leapcnt: read_u32(header, 28)? as usize,
        timecnt: read_u32(header, 32)? as usize,
        typecnt: read_u32(header, 36)? as usize,
        charcnt: read_u32(header, 40)? as usize,
    };
    if counts.typecnt == 0 {
        return Err(invalid_tzif("no local time types"));
    }
    Ok((version, counts))
}

/// Returns the size of a TZif data block.
fn block_size(counts: &Counts, time_size: usize) -> Result<usize, TimeZoneError> {
    let mut size = 0usize;
    let mut add = |value: usize| -> Result<(), TimeZoneError> {
        size = size
            .checked_add(value)
            .ok_or_else(|| invalid_tzif("data block size overflow"))?;
        Ok(())
    };
    add(counts
        .timecnt
        .checked_mul(time_size + 1)
        .ok_or_else(|| invalid_tzif("transition count overflow"))?)?;
    add(counts
        .typecnt
        .checked_mul(6)
        .ok_or_else(|| invalid_tzif("type count overflow"))?)?;
    add(counts.charcnt)?;
    add(counts
        .leapcnt
        .checked_mul(time_size + 4)
        .ok_or_else(|| invalid_tzif("leap count overflow"))?)?;
    add(counts.isstdcnt)?;
    add(counts.isutcnt)?;
    Ok(size)
}

/// A parsed TZif data block.
struct ParsedBlock {
    transitions: Vec<i64>,
    transition_types: Vec<usize>,
    types: Vec<LocalTimeType>,
    end: usize,
}

/// Parses one TZif data block.
fn parse_block(
    bytes: &[u8],
    start: usize,
    counts: &Counts,
    time_size: usize,
) -> Result<ParsedBlock, TimeZoneError> {
    let mut position = start;
    let mut transitions = Vec::with_capacity(counts.timecnt);
    for _ in 0..counts.timecnt {
        let value = if time_size == 8 {
            read_i64_at(bytes, position)?
        } else {
            i64::from(read_i32_at(bytes, position)?)
        };
        transitions.push(value);
        position += time_size;
    }
    let mut transition_types = Vec::with_capacity(counts.timecnt);
    for _ in 0..counts.timecnt {
        let index = *bytes
            .get(position)
            .ok_or_else(|| invalid_tzif("truncated transition types"))?
            as usize;
        if index >= counts.typecnt {
            return Err(invalid_tzif("transition type index out of range"));
        }
        transition_types.push(index);
        position += 1;
    }
    let mut raw_types = Vec::with_capacity(counts.typecnt);
    for _ in 0..counts.typecnt {
        let offset = read_i32_at(bytes, position)?;
        let is_dst = *bytes
            .get(position + 4)
            .ok_or_else(|| invalid_tzif("truncated type record"))?;
        let abbreviation_index = *bytes
            .get(position + 5)
            .ok_or_else(|| invalid_tzif("truncated type record"))?
            as usize;
        raw_types.push((offset, is_dst, abbreviation_index));
        position += 6;
    }
    let designations = bytes
        .get(position..position + counts.charcnt)
        .ok_or_else(|| invalid_tzif("truncated abbreviations"))?;
    position += counts.charcnt;
    let mut types = Vec::with_capacity(raw_types.len());
    for (offset, is_dst, abbreviation_index) in raw_types {
        if abbreviation_index >= designations.len() {
            return Err(invalid_tzif("abbreviation index out of range"));
        }
        let rest = &designations[abbreviation_index..];
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| invalid_tzif("unterminated abbreviation"))?;
        let abbreviation = std::str::from_utf8(&rest[..end])
            .map_err(|_| invalid_tzif("abbreviation is not UTF-8"))?
            .to_owned();
        types.push(LocalTimeType {
            offset,
            is_dst: is_dst != 0,
            abbreviation,
        });
    }
    position += counts.leapcnt * (time_size + 4);
    position += counts.isstdcnt;
    position += counts.isutcnt;
    if position > bytes.len() {
        return Err(invalid_tzif("truncated data block"));
    }
    Ok(ParsedBlock {
        transitions,
        transition_types,
        types,
        end: position,
    })
}

/// Reads a big-endian `u32`.
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, TimeZoneError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| invalid_tzif("truncated integer"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a big-endian `i32`.
fn read_i32_at(bytes: &[u8], offset: usize) -> Result<i32, TimeZoneError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| invalid_tzif("truncated integer"))?;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a big-endian `i64`.
fn read_i64_at(bytes: &[u8], offset: usize) -> Result<i64, TimeZoneError> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| invalid_tzif("truncated integer"))?;
    Ok(i64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// Builds an invalid TZif error.
fn invalid_tzif(message: impl Into<String>) -> TimeZoneError {
    TimeZoneError::InvalidTzif(message.into())
}

/// A parsed POSIX TZ string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PosixTz {
    standard_abbreviation: String,
    standard_offset: i32,
    daylight: Option<PosixDaylight>,
}

/// Daylight rule in a POSIX TZ string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PosixDaylight {
    abbreviation: String,
    offset: i32,
    start: PosixRule,
    end: PosixRule,
}

/// A POSIX DST transition rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PosixRule {
    /// `M<m>.<w>.<d>`: month, week, weekday.
    Month {
        /// Month, 1-12.
        month: u32,
        /// Week, 1-5 (5 means last).
        week: u8,
        /// Weekday, 0-6 with Sunday as 0.
        weekday: u8,
        /// Local time in seconds after midnight.
        seconds: i32,
    },
    /// `J<n>`: one-based day of year, ignoring February 29.
    Julian {
        /// Day, 1-365.
        day: u16,
        /// Local time in seconds after midnight.
        seconds: i32,
    },
    /// `<n>`: zero-based day of year, counting February 29.
    Day {
        /// Day, 0-365.
        day: u16,
        /// Local time in seconds after midnight.
        seconds: i32,
    },
}

impl PosixRule {
    /// Returns the local time of day in seconds.
    const fn seconds(self) -> i32 {
        match self {
            Self::Month { seconds, .. }
            | Self::Julian { seconds, .. }
            | Self::Day { seconds, .. } => seconds,
        }
    }
}

impl PosixTz {
    /// Returns the UTC offset at `epoch_seconds`.
    fn offset_at(&self, epoch_seconds: i64) -> i32 {
        if self.is_dst_at(epoch_seconds) {
            self.daylight
                .as_ref()
                .map_or(self.standard_offset, |daylight| daylight.offset)
        } else {
            self.standard_offset
        }
    }

    /// Returns the abbreviation at `epoch_seconds`.
    fn abbreviation_at(&self, epoch_seconds: i64) -> &str {
        if self.is_dst_at(epoch_seconds) {
            self.daylight
                .as_ref()
                .map_or(&self.standard_abbreviation, |daylight| {
                    &daylight.abbreviation
                })
        } else {
            &self.standard_abbreviation
        }
    }

    /// Returns whether daylight saving time is active.
    fn is_dst_at(&self, epoch_seconds: i64) -> bool {
        let Some(daylight) = &self.daylight else {
            return false;
        };
        let Some(year) = year_of_epoch(epoch_seconds) else {
            return false;
        };
        let (Some(start), Some(end)) = (
            rule_transition(year, &daylight.start, self.standard_offset),
            rule_transition(year, &daylight.end, daylight.offset),
        ) else {
            return false;
        };
        if start < end {
            epoch_seconds >= start && epoch_seconds < end
        } else {
            epoch_seconds >= start || epoch_seconds < end
        }
    }
}

/// Parses a POSIX TZ string.
fn parse_posix_tz(text: &str) -> Option<PosixTz> {
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let (standard_abbreviation, mut index) = parse_tz_name(bytes, 0)?;
    let (standard_offset, next) = parse_tz_offset(bytes, index)?;
    index = next;
    if index == bytes.len() {
        return Some(PosixTz {
            standard_abbreviation,
            standard_offset,
            daylight: None,
        });
    }
    let (abbreviation, next) = parse_tz_name(bytes, index)?;
    index = next;
    let (offset, next) = if bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b'+' | b'-' | b'0'..=b'9'))
    {
        parse_tz_offset(bytes, index)?
    } else {
        (standard_offset + 3600, index)
    };
    index = next;
    if bytes.get(index) != Some(&b',') {
        return None;
    }
    let (start, next) = parse_posix_rule(bytes, index + 1)?;
    index = next;
    if bytes.get(index) != Some(&b',') {
        return None;
    }
    let (end, next) = parse_posix_rule(bytes, index + 1)?;
    if next != bytes.len() {
        return None;
    }
    Some(PosixTz {
        standard_abbreviation,
        standard_offset,
        daylight: Some(PosixDaylight {
            abbreviation,
            offset,
            start,
            end,
        }),
    })
}

/// Parses a POSIX TZ name.
fn parse_tz_name(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if bytes.get(start) == Some(&b'<') {
        let end = bytes[start + 1..].iter().position(|byte| *byte == b'>')? + start + 1;
        let name = std::str::from_utf8(&bytes[start + 1..end]).ok()?.to_owned();
        Some((name, end + 1))
    } else {
        let mut end = start;
        while bytes
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        {
            end += 1;
        }
        if end - start < 3 {
            return None;
        }
        let name = std::str::from_utf8(&bytes[start..end]).ok()?.to_owned();
        Some((name, end))
    }
}

/// Parses a POSIX TZ offset and returns the UTC offset.
fn parse_tz_offset(bytes: &[u8], start: usize) -> Option<(i32, usize)> {
    let mut index = start;
    let mut sign = 1i32;
    if bytes.get(index) == Some(&b'-') {
        sign = -1;
        index += 1;
    } else if bytes.get(index) == Some(&b'+') {
        index += 1;
    }
    let (hours, next) = parse_digits(bytes, index)?;
    index = next;
    let mut minutes = 0i32;
    let mut seconds = 0i32;
    if bytes.get(index) == Some(&b':') {
        let (value, next) = parse_digits(bytes, index + 1)?;
        minutes = value;
        index = next;
        if bytes.get(index) == Some(&b':') {
            let (value, next) = parse_digits(bytes, index + 1)?;
            seconds = value;
            index = next;
        }
    }
    if minutes > 59 || seconds > 59 {
        return None;
    }
    let west = sign * (hours * 3600 + minutes * 60 + seconds);
    Some((-west, index))
}

/// Parses ASCII digits.
fn parse_digits(bytes: &[u8], start: usize) -> Option<(i32, usize)> {
    let mut end = start;
    while bytes.get(end).is_some_and(|byte| byte.is_ascii_digit()) {
        end += 1;
    }
    if end == start {
        return None;
    }
    let text = std::str::from_utf8(&bytes[start..end]).ok()?;
    Some((text.parse().ok()?, end))
}

/// Parses a POSIX DST rule.
fn parse_posix_rule(bytes: &[u8], start: usize) -> Option<(PosixRule, usize)> {
    let first = *bytes.get(start)?;
    match first {
        b'M' => {
            let (month, next) = parse_digits(bytes, start + 1)?;
            if bytes.get(next) != Some(&b'.') {
                return None;
            }
            let (week, next) = parse_digits(bytes, next + 1)?;
            if bytes.get(next) != Some(&b'.') {
                return None;
            }
            let (weekday, next) = parse_digits(bytes, next + 1)?;
            if !(1..=12).contains(&month) || !(1..=5).contains(&week) || !(0..=6).contains(&weekday)
            {
                return None;
            }
            let (seconds, next) = parse_rule_time(bytes, next)?;
            Some((
                PosixRule::Month {
                    month: month as u32,
                    week: week as u8,
                    weekday: weekday as u8,
                    seconds,
                },
                next,
            ))
        }
        b'J' => {
            let (day, next) = parse_digits(bytes, start + 1)?;
            if !(1..=365).contains(&day) {
                return None;
            }
            let (seconds, next) = parse_rule_time(bytes, next)?;
            Some((
                PosixRule::Julian {
                    day: day as u16,
                    seconds,
                },
                next,
            ))
        }
        b'0'..=b'9' => {
            let (day, next) = parse_digits(bytes, start)?;
            if !(0..=365).contains(&day) {
                return None;
            }
            let (seconds, next) = parse_rule_time(bytes, next)?;
            Some((
                PosixRule::Day {
                    day: day as u16,
                    seconds,
                },
                next,
            ))
        }
        _ => None,
    }
}

/// Parses an optional `/time` rule suffix.
fn parse_rule_time(bytes: &[u8], next: usize) -> Option<(i32, usize)> {
    if bytes.get(next) == Some(&b'/') {
        let (offset, after) = parse_tz_offset(bytes, next + 1)?;
        Some((-offset, after))
    } else {
        Some((2 * 3600, next))
    }
}

/// Returns the UTC instant of a POSIX rule in `year`.
fn rule_transition(year: i32, rule: &PosixRule, offset_before: i32) -> Option<i64> {
    let date = rule_date(year, rule)?;
    Some(
        date.days_since_unix_epoch() * 86_400 + i64::from(rule.seconds())
            - i64::from(offset_before),
    )
}

/// Returns the date selected by a POSIX rule.
fn rule_date(year: i32, rule: &PosixRule) -> Option<Date> {
    match rule {
        PosixRule::Month {
            month,
            week,
            weekday,
            ..
        } => {
            let first = Date::from_ymd(year, *month, 1).ok()?;
            let first_weekday = (first.days_since_unix_epoch() + 4).rem_euclid(7);
            let mut day =
                1 + (i64::from(*weekday) + 7 - first_weekday) % 7 + (i64::from(*week) - 1) * 7;
            let month_days = i64::from(days_in_month(year, *month));
            while day > month_days {
                day -= 7;
            }
            Date::from_ymd(year, *month, day as u32).ok()
        }
        PosixRule::Julian { day, .. } => date_from_day_of_year(year, i32::from(*day) - 1, true),
        PosixRule::Day { day, .. } => date_from_day_of_year(year, i32::from(*day), false),
    }
}

/// Returns the date for a zero-based day of year.
fn date_from_day_of_year(year: i32, day: i32, julian: bool) -> Option<Date> {
    let mut remaining = day;
    for month in 1..=12 {
        let length = if julian && month == 2 {
            28
        } else {
            days_in_month(year, month) as i32
        };
        if remaining < length {
            return Date::from_ymd(year, month, (remaining + 1) as u32).ok();
        }
        remaining -= length;
    }
    None
}

/// Returns the year containing `epoch_seconds`.
fn year_of_epoch(epoch_seconds: i64) -> Option<i32> {
    let days = epoch_seconds.div_euclid(86_400);
    let postgres_days = days.checked_sub(i64::from(10_957))?;
    let postgres_days = i32::try_from(postgres_days).ok()?;
    Some(Date::from_days(postgres_days).to_ymd().0)
}

/// Returns the number of days in a month.
fn days_in_month(year: i32, month: u32) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

/// A time zone: either a fixed offset or a named TZif zone.
#[derive(Clone, Debug)]
pub struct TimeZone {
    kind: TimeZoneKind,
    name: Option<Arc<str>>,
}

/// Backing data for a time zone.
#[derive(Clone, Debug)]
enum TimeZoneKind {
    Fixed(i32),
    Zone(Arc<TzifZone>),
}

impl TimeZone {
    /// UTC as a fixed `+00` offset.
    pub const UTC: Self = Self {
        kind: TimeZoneKind::Fixed(0),
        name: None,
    };

    /// Creates a fixed offset in seconds east of UTC.
    pub const fn from_offset_seconds(offset_seconds: i32) -> Self {
        Self {
            kind: TimeZoneKind::Fixed(offset_seconds),
            name: None,
        }
    }

    /// Creates a named zone from parsed TZif data.
    pub fn from_zone(name: impl Into<Arc<str>>, zone: Arc<TzifZone>) -> Self {
        Self {
            kind: TimeZoneKind::Zone(zone),
            name: Some(name.into()),
        }
    }

    /// Returns the zone name for a named zone.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the UTC offset in seconds at `epoch_seconds`.
    pub fn utc_offset_at(&self, epoch_seconds: i64) -> i32 {
        match &self.kind {
            TimeZoneKind::Fixed(offset) => *offset,
            TimeZoneKind::Zone(zone) => zone.utc_offset_at(epoch_seconds),
        }
    }

    /// Returns the abbreviation at `epoch_seconds`.
    pub fn abbreviation_at(&self, epoch_seconds: i64) -> String {
        match &self.kind {
            TimeZoneKind::Fixed(offset) => format_offset(*offset),
            TimeZoneKind::Zone(zone) => zone.abbreviation_at(epoch_seconds).to_owned(),
        }
    }

    /// Returns whether daylight saving time is in effect at `epoch_seconds`.
    pub fn is_dst_at(&self, epoch_seconds: i64) -> bool {
        match &self.kind {
            TimeZoneKind::Fixed(_) => false,
            TimeZoneKind::Zone(zone) => zone.is_dst_at(epoch_seconds),
        }
    }

    /// Converts a local wall-clock time (Unix seconds) to UTC.
    ///
    /// Returns [`LocalTimeError::Ambiguous`] for a repeated local time and
    /// [`LocalTimeError::Gap`] for a skipped local time.
    pub fn local_to_utc(&self, local: i64) -> Result<i64, LocalTimeError> {
        let mut offsets = Vec::new();
        for probe in [
            local.saturating_sub(2 * 86_400),
            local,
            local.saturating_add(2 * 86_400),
        ] {
            offsets.push(self.utc_offset_at(probe));
        }
        offsets.sort_unstable();
        offsets.dedup();
        let mut candidates = Vec::new();
        for offset in offsets {
            let candidate = local - i64::from(offset);
            if self.utc_offset_at(candidate) == offset {
                candidates.push(candidate);
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        match candidates.as_slice() {
            [single] => Ok(*single),
            [earlier, later, ..] => Err(LocalTimeError::Ambiguous {
                earlier: *earlier,
                later: *later,
            }),
            [] => Err(LocalTimeError::Gap {
                before_offset: self.utc_offset_at(local.saturating_sub(2 * 86_400)),
                after_offset: self.utc_offset_at(local.saturating_add(2 * 86_400)),
            }),
        }
    }

    /// Converts a local wall-clock time, resolving folds and gaps.
    ///
    /// Ambiguous times choose the earlier UTC instant. Skipped times move
    /// forward by the gap, which is equivalent to applying the pre-transition
    /// offset.
    pub fn local_to_utc_resolved(&self, local: i64) -> i64 {
        match self.local_to_utc(local) {
            Ok(value) => value,
            Err(LocalTimeError::Ambiguous { earlier, .. }) => earlier,
            Err(LocalTimeError::Gap { before_offset, .. }) => local - i64::from(before_offset),
            Err(LocalTimeError::OutOfRange) => local,
        }
    }

    /// Converts a UTC instant (Unix seconds) to local wall-clock time.
    pub fn utc_to_local(&self, utc: i64) -> i64 {
        utc + i64::from(self.utc_offset_at(utc))
    }

    /// Returns PostgreSQL-style offset text for fixed zones, or the
    /// abbreviation at the Unix epoch for named zones.
    pub fn offset_text(&self) -> String {
        match &self.kind {
            TimeZoneKind::Fixed(offset) => format_offset(*offset),
            TimeZoneKind::Zone(zone) => zone.abbreviation_at(0).to_owned(),
        }
    }
}

impl fmt::Display for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => f.write_str(name),
            None => {
                let TimeZoneKind::Fixed(offset) = &self.kind else {
                    return f.write_str("zone");
                };
                f.write_str(&format_offset(*offset))
            }
        }
    }
}

/// Formats a UTC offset in seconds as PostgreSQL-style text.
pub fn format_offset(offset: i32) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    let hours = absolute / 3600;
    let minutes = absolute % 3600 / 60;
    let seconds = absolute % 60;
    if seconds != 0 {
        format!("{sign}{hours:02}:{minutes:02}:{seconds:02}")
    } else if minutes != 0 {
        format!("{sign}{hours:02}:{minutes:02}")
    } else {
        format!("{sign}{hours:02}")
    }
}

/// A zone database with a bounded, case-sensitive cache.
#[derive(Debug)]
pub struct TimeZoneDatabase {
    root: PathBuf,
    embedded_only: bool,
    cache: HashMap<String, TimeZone>,
    order: VecDeque<String>,
    capacity: usize,
}

impl Default for TimeZoneDatabase {
    fn default() -> Self {
        Self::new(DEFAULT_ZONEINFO_ROOT)
    }
}

impl TimeZoneDatabase {
    /// Creates a database rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            embedded_only: false,
            cache: HashMap::new(),
            order: VecDeque::new(),
            capacity: 64,
        }
    }

    /// Creates a database backed only by the embedded zones.
    pub fn embedded() -> Self {
        Self {
            root: PathBuf::from("<embedded>"),
            embedded_only: true,
            cache: HashMap::new(),
            order: VecDeque::new(),
            capacity: 64,
        }
    }

    /// Sets the maximum number of cached zones.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// Returns the configured root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a zone name case-sensitively, or a fixed offset setting.
    ///
    /// # Errors
    ///
    /// Returns [`TimeZoneError::ZoneNotFound`] when the name is absent and
    /// [`TimeZoneError::InvalidTzif`] for malformed zone data.
    pub fn resolve(&mut self, name: &str) -> Result<TimeZone, TimeZoneError> {
        if let Some(offset) = parse_fixed_offset(name) {
            return Ok(TimeZone::from_offset_seconds(offset));
        }
        if let Some(cached) = self.cache.get(name) {
            return Ok(cached.clone());
        }
        let zone = if self.embedded_only {
            let bytes = embedded_zone(name).ok_or_else(|| TimeZoneError::ZoneNotFound {
                name: name.to_owned(),
                root: self.root.display().to_string(),
            })?;
            Arc::new(TzifZone::parse(bytes)?)
        } else {
            let path = self.root.join(name);
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(TimeZoneError::ZoneNotFound {
                        name: name.to_owned(),
                        root: self.root.display().to_string(),
                    });
                }
                Err(error) => {
                    return Err(TimeZoneError::Io {
                        path: path.display().to_string(),
                        message: error.to_string(),
                    });
                }
            };
            Arc::new(TzifZone::parse(&bytes)?)
        };
        let timezone = TimeZone::from_zone(name, zone);
        if self.cache.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.cache.remove(&oldest);
            }
        }
        self.order.push_back(name.to_owned());
        self.cache.insert(name.to_owned(), timezone.clone());
        Ok(timezone)
    }

    /// Resolves a `SET TIME ZONE` setting: a zone name or fixed offset.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`TimeZoneDatabase::resolve`].
    pub fn set_time_zone(&mut self, setting: &str) -> Result<TimeZone, TimeZoneError> {
        self.resolve(setting.trim())
    }
}

/// Returns embedded TZif bytes for `name`.
pub fn embedded_zone(name: &str) -> Option<&'static [u8]> {
    EMBEDDED_ZONES
        .iter()
        .find(|(zone, _)| *zone == name)
        .map(|(_, bytes)| *bytes)
}

/// Parses a fixed offset setting such as `+05:30`, `-08`, or `UTC+2`.
fn parse_fixed_offset(text: &str) -> Option<i32> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("UTC") || text.eq_ignore_ascii_case("GMT") {
        return None;
    }
    let rest = text
        .strip_prefix("UTC")
        .or_else(|| text.strip_prefix("GMT"))
        .unwrap_or(text);
    let (sign, rest) = match rest.as_bytes().first() {
        Some(b'+') => (1, &rest[1..]),
        Some(b'-') => (-1, &rest[1..]),
        _ => return None,
    };
    let (hours, minutes, seconds) = if let Some((hours, rest)) = rest.split_once(':') {
        let hours: i32 = hours.parse().ok()?;
        if let Some((minutes, seconds)) = rest.split_once(':') {
            (hours, minutes.parse().ok()?, seconds.parse().ok()?)
        } else {
            (hours, rest.parse().ok()?, 0)
        }
    } else if rest.len() > 2 {
        let split = rest.len() - 2;
        (rest[..split].parse().ok()?, rest[split..].parse().ok()?, 0)
    } else {
        (rest.parse().ok()?, 0, 0)
    };
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60 + seconds))
}

/// Converts a timestamp without time zone to `timestamptz` in `zone`.
///
/// # Errors
///
/// Returns [`LocalTimeError`] for ambiguous or skipped local times.
pub fn timestamp_to_tz(value: Timestamp, zone: &TimeZone) -> Result<TimestampTz, LocalTimeError> {
    let local_micros = value
        .micros()
        .checked_add(POSTGRES_EPOCH_MICROS)
        .ok_or(LocalTimeError::OutOfRange)?;
    let local_seconds = local_micros.div_euclid(1_000_000);
    let subsecond = local_micros.rem_euclid(1_000_000);
    let utc_seconds = zone.local_to_utc(local_seconds)?;
    let utc_micros = utc_seconds
        .checked_mul(1_000_000)
        .and_then(|value| value.checked_add(subsecond))
        .and_then(|value| value.checked_sub(POSTGRES_EPOCH_MICROS))
        .ok_or(LocalTimeError::OutOfRange)?;
    Ok(TimestampTz::from_micros(utc_micros))
}

/// Converts a `timestamptz` to a timestamp without time zone in `zone`.
pub fn tz_to_timestamp(value: TimestampTz, zone: &TimeZone) -> Timestamp {
    let utc_micros = value.micros().saturating_add(POSTGRES_EPOCH_MICROS);
    let utc_seconds = utc_micros.div_euclid(1_000_000);
    let subsecond = utc_micros.rem_euclid(1_000_000);
    let local_micros = utc_seconds
        .saturating_mul(1_000_000)
        .saturating_add(subsecond)
        .saturating_add(i64::from(zone.utc_offset_at(utc_seconds)).saturating_mul(1_000_000))
        .saturating_sub(POSTGRES_EPOCH_MICROS);
    Timestamp::from_micros(local_micros)
}
