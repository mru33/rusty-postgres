//! Miscellaneous functions: `format`, `to_char`, `pg_typeof` and NULL
//! counting.

use std::f64::consts::PI;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT8, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_INT8_ARRAY,
    OID_INTERVAL, OID_NUMERIC, OID_NUMERIC_ARRAY, OID_OID, OID_TEXT, OID_TIMESTAMP,
    OID_TIMESTAMP_ARRAY, OID_TIMESTAMPTZ, OID_TIMESTAMPTZ_ARRAY, OID_XID, OID_XID8,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::{OID_ANY, Registry, scalar};
use crate::text::{quote_identifier, quote_literal_text};

/// `void`, the result type of `setseed`.
const OID_VOID: u32 = 2278;

/// Maximum number of values a stub series will materialize.
const MAX_SERIES: usize = 1_000_000;

/// State of the deterministic pseudo-random generator.
static RANDOM_STATE: Mutex<Option<u64>> = Mutex::new(None);

/// Registers the miscellaneous functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "format",
        &[OID_TEXT, OID_ANY],
        OID_TEXT,
        false,
        format,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_NUMERIC, OID_TEXT],
        OID_TEXT,
        true,
        to_char_numeric,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_TIMESTAMP, OID_TEXT],
        OID_TEXT,
        true,
        to_char_timestamp,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_DATE, OID_TEXT],
        OID_TEXT,
        true,
        to_char_date,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_TIMESTAMPTZ, OID_TEXT],
        OID_TEXT,
        true,
        to_char_timestamptz,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_INTERVAL, OID_TEXT],
        OID_TEXT,
        true,
        to_char_interval,
    )?;
    scalar(
        registry,
        "to_char",
        &[OID_FLOAT8, OID_TEXT],
        OID_TEXT,
        true,
        to_char_numeric,
    )?;
    scalar(
        registry,
        "to_number",
        &[OID_TEXT, OID_TEXT],
        OID_NUMERIC,
        true,
        to_number,
    )?;
    scalar(
        registry,
        "to_date",
        &[OID_TEXT, OID_TEXT],
        OID_DATE,
        true,
        to_date,
    )?;
    scalar(
        registry,
        "to_timestamp",
        &[OID_TEXT, OID_TEXT],
        OID_TIMESTAMPTZ,
        true,
        to_timestamp_text,
    )?;
    scalar(
        registry,
        "to_timestamp",
        &[OID_FLOAT8],
        OID_TIMESTAMPTZ,
        true,
        to_timestamp_epoch,
    )?;
    scalar(
        registry,
        "pg_typeof",
        &[OID_ANY],
        OID_TEXT,
        false,
        pg_typeof,
    )?;
    scalar(
        registry,
        "num_nulls",
        &[OID_ANY],
        OID_INT4,
        false,
        num_nulls,
    )?;
    scalar(
        registry,
        "num_nonnulls",
        &[OID_ANY],
        OID_INT4,
        false,
        num_nonnulls,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT4, OID_INT4],
        OID_INT4_ARRAY,
        true,
        generate_series,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT4, OID_INT4, OID_INT4],
        OID_INT4_ARRAY,
        true,
        generate_series,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT8, OID_INT8],
        OID_INT8_ARRAY,
        true,
        generate_series_int8,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_INT8, OID_INT8, OID_INT8],
        OID_INT8_ARRAY,
        true,
        generate_series_int8,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC_ARRAY,
        true,
        generate_series_numeric,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_NUMERIC, OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC_ARRAY,
        true,
        generate_series_numeric,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_TIMESTAMP, OID_TIMESTAMP, OID_INTERVAL],
        OID_TIMESTAMP_ARRAY,
        true,
        generate_series_timestamp,
    )?;
    scalar(
        registry,
        "generate_series",
        &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ, OID_INTERVAL],
        OID_TIMESTAMPTZ_ARRAY,
        true,
        generate_series_timestamptz,
    )?;
    for (name, function) in [
        ("random", random as crate::function::ScalarFn),
        ("random_normal", random_normal),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_FLOAT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    registry.register_builtin(
        "setseed",
        &[OID_FLOAT8],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(setseed),
    )?;
    registry.register_builtin(
        "pg_sleep",
        &[OID_FLOAT8],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_sleep),
    )?;
    registry.register_builtin(
        "pg_sleep_for",
        &[OID_INTERVAL],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_sleep_for),
    )?;
    registry.register_builtin(
        "pg_sleep_until",
        &[OID_TIMESTAMPTZ],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_sleep_until),
    )?;
    scalar(
        registry,
        "makeaclitem",
        &[OID_OID, OID_OID, OID_TEXT, OID_BOOL],
        OID_TEXT,
        true,
        makeaclitem,
    )?;
    for args in [&[OID_XID][..], &[OID_XID8]] {
        registry.register_builtin(
            "mxid_age",
            args,
            OID_INT4,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(mxid_age),
        )?;
    }
    Ok(())
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// `format(template, ...)` with `%s`, `%I`, `%L`, `%%`, optional width,
/// `-` left alignment, and positional arguments (`%2$s`).
fn format(args: &[Datum]) -> Result<Datum, FuncError> {
    let template = match args.first() {
        Some(Datum::Text(template)) => template,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let values = &args[1..];
    let mut out = String::new();
    let mut next = 0usize;
    let mut characters = template.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '%' {
            out.push(character);
            continue;
        }
        let mut positional: Option<usize> = None;
        let saved = characters.clone();
        let mut digits = String::new();
        while let Some(digit) = characters.peek().copied() {
            if digit.is_ascii_digit() {
                digits.push(digit);
                characters.next();
            } else {
                break;
            }
        }
        if !digits.is_empty() {
            if characters.peek() == Some(&'$') {
                characters.next();
                let position: usize = digits
                    .parse()
                    .map_err(|_| FuncError::InvalidArgument("invalid format() position".into()))?;
                if position == 0 {
                    return Err(FuncError::InvalidArgument(
                        "format() position must be at least 1".into(),
                    ));
                }
                positional = Some(position - 1);
            } else {
                characters = saved;
            }
        }
        let mut left_aligned = false;
        if characters.peek() == Some(&'-') {
            left_aligned = true;
            characters.next();
        }
        let mut width_text = String::new();
        while let Some(digit) = characters.peek().copied() {
            if digit.is_ascii_digit() {
                width_text.push(digit);
                characters.next();
            } else {
                break;
            }
        }
        let width: usize = width_text.parse().unwrap_or(0);
        let specifier = match characters.next() {
            Some('%') => {
                out.push('%');
                continue;
            }
            Some(specifier) => specifier,
            None => {
                return Err(FuncError::InvalidArgument(
                    "unterminated format() type specifier".into(),
                ));
            }
        };
        if !matches!(specifier, 's' | 'I' | 'L') {
            return Err(FuncError::InvalidArgument(format!(
                "unrecognized format() type specifier \"{specifier}\""
            )));
        }
        let index = match positional {
            Some(index) => index,
            None => {
                let index = next;
                next += 1;
                index
            }
        };
        let value = values
            .get(index)
            .ok_or_else(|| FuncError::InvalidArgument("too few arguments for format()".into()))?;
        let rendered = match specifier {
            's' => {
                if value.is_null() {
                    String::new()
                } else {
                    value.to_string()
                }
            }
            'I' => match value {
                Datum::Null => {
                    return Err(FuncError::InvalidArgument(
                        "null values cannot be formatted as an SQL identifier".into(),
                    ));
                }
                other => quote_identifier(&other.to_string()),
            },
            _ => match value {
                Datum::Null => "NULL".to_owned(),
                other => quote_literal_text(&other.to_string()),
            },
        };
        let rendered_width = rendered.chars().count();
        if width > rendered_width {
            let padding = width - rendered_width;
            if left_aligned {
                out.push_str(&rendered);
                out.extend(std::iter::repeat_n(' ', padding));
            } else {
                out.extend(std::iter::repeat_n(' ', padding));
                out.push_str(&rendered);
            }
        } else {
            out.push_str(&rendered);
        }
    }
    Ok(Datum::Text(out))
}

/// Returns the numeric value of a datum as `f64` for template formatting.
fn numeric_as_f64(value: &Datum) -> Result<f64, FuncError> {
    match value {
        Datum::Int2(value) => Ok(f64::from(*value)),
        Datum::Int4(value) => Ok(f64::from(*value)),
        Datum::Int8(value) => Ok(*value as f64),
        Datum::Float4(value) => Ok(f64::from(*value)),
        Datum::Float8(value) => Ok(*value),
        Datum::Numeric(value) => Ok(value.to_string().parse().unwrap_or(f64::NAN)),
        other => Err(wrong_type("numeric", Some(other))),
    }
}

/// Formats a number with a PostgreSQL `to_char` numeric template (`9`, `0`,
/// `.`, `,`, and the `FM` fill-mode prefix).
fn format_numeric(value: f64, pattern: &str) -> String {
    let (fill_mode, pattern) = if pattern.len() >= 2 && pattern[..2].eq_ignore_ascii_case("FM") {
        (true, &pattern[2..])
    } else {
        (false, pattern)
    };
    let (integer_pattern, fraction_pattern) = match pattern.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (pattern, ""),
    };
    let integer_places = integer_pattern
        .chars()
        .filter(|character| matches!(character, '9' | '0'))
        .count()
        .max(1);
    let fraction_places = fraction_pattern
        .chars()
        .filter(|character| matches!(character, '9' | '0'))
        .count();
    let negative = value.is_sign_negative() && value != 0.0;
    let absolute = value.abs();
    let factor = 10f64.powi(fraction_places as i32);
    let rounded = (absolute * factor + 0.5).floor() / factor;
    let rendered = format!("{:.*}", fraction_places, rounded);
    let (integer_text, fraction_text) = match rendered.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (rendered.as_str(), ""),
    };
    let digit_count = integer_text.chars().filter(char::is_ascii_digit).count();
    if digit_count > integer_places {
        let mut out = "#".repeat(integer_places);
        if fraction_places > 0 {
            out.push('.');
            out.push_str(&"#".repeat(fraction_places));
        }
        return out;
    }
    let mut integer_text = integer_text.to_owned();
    if integer_pattern.contains(',') {
        integer_text = group_thousands(&integer_text);
    }
    let pad_character = if integer_pattern.starts_with('0') {
        '0'
    } else {
        ' '
    };
    let padding = integer_places.saturating_sub(digit_count);
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if !fill_mode {
        for _ in 0..padding {
            out.push(pad_character);
        }
    }
    out.push_str(&integer_text);
    if fraction_places > 0 {
        let fraction = if fill_mode {
            fraction_text.trim_end_matches('0')
        } else {
            fraction_text
        };
        if !fraction.is_empty() {
            out.push('.');
            out.push_str(fraction);
        }
    }
    out
}

/// Inserts thousands separators into a digit string.
fn group_thousands(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index != 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

/// `to_char(numeric, template)`.
fn to_char_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_as_f64(args.first().unwrap_or(&Datum::Null))?;
    let pattern = text_arg(args, 1)?;
    Ok(Datum::Text(format_numeric(value, pattern)))
}

/// One token of a `to_number` template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumberTemplateToken {
    /// `9` or `0`: a digit position.
    Digit,
    /// `D`/`d` or `.`: a decimal point.
    Decimal,
    /// `G`/`g` or `,`: a group separator.
    Group,
    /// `L`/`l`: a currency symbol.
    Currency,
    /// `S`/`s`: a leading or trailing sign.
    Sign,
    /// `SG`/`sg`: a leading or trailing sign (either sign).
    SignAny,
    /// `MI`/`mi`: a trailing minus sign.
    MinusPost,
    /// `PL`/`pl`: a trailing plus sign.
    PlusPost,
    /// `PR`/`pr`: angle-bracket negative notation.
    Brackets,
    /// Any other literal character.
    Literal(char),
}

/// Checks whether `chars[index..]` starts with `pattern`, ignoring ASCII case.
fn starts_with_ignore_ascii_case(chars: &[char], index: usize, pattern: &str) -> bool {
    let mut position = index;
    for expected in pattern.chars() {
        match chars.get(position) {
            Some(actual) if actual.eq_ignore_ascii_case(&expected) => position += 1,
            _ => return false,
        }
    }
    true
}

/// Splits a `to_number` template into tokens.
fn tokenize_number_template(template: &str) -> Result<Vec<NumberTemplateToken>, FuncError> {
    let chars: Vec<char> = template.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if starts_with_ignore_ascii_case(&chars, index, "FM") {
            index += 2;
            continue;
        }
        if starts_with_ignore_ascii_case(&chars, index, "MI") {
            tokens.push(NumberTemplateToken::MinusPost);
            index += 2;
            continue;
        }
        if starts_with_ignore_ascii_case(&chars, index, "PL") {
            tokens.push(NumberTemplateToken::PlusPost);
            index += 2;
            continue;
        }
        if starts_with_ignore_ascii_case(&chars, index, "PR") {
            tokens.push(NumberTemplateToken::Brackets);
            index += 2;
            continue;
        }
        if starts_with_ignore_ascii_case(&chars, index, "SG") {
            tokens.push(NumberTemplateToken::SignAny);
            index += 2;
            continue;
        }
        if starts_with_ignore_ascii_case(&chars, index, "TH") {
            // PostgreSQL skips the input characters matching a TH suffix.
            index += 2;
            continue;
        }
        let character = chars[index];
        if character == '"' {
            // A double-quoted string is literal text in PostgreSQL templates.
            index += 1;
            while index < chars.len() && chars[index] != '"' {
                tokens.push(NumberTemplateToken::Literal(chars[index]));
                index += 1;
            }
            if index < chars.len() {
                index += 1;
            }
            continue;
        }
        let token = match character {
            '9' | '0' => NumberTemplateToken::Digit,
            'D' | 'd' | '.' => NumberTemplateToken::Decimal,
            'G' | 'g' | ',' => NumberTemplateToken::Group,
            'L' | 'l' => NumberTemplateToken::Currency,
            'S' | 's' => NumberTemplateToken::Sign,
            _ => NumberTemplateToken::Literal(character),
        };
        tokens.push(token);
        index += 1;
    }
    if tokens
        .iter()
        .filter(|token| **token == NumberTemplateToken::Decimal)
        .count()
        > 1
    {
        return Err(FuncError::InvalidArgument(
            "multiple decimal points".to_owned(),
        ));
    }
    Ok(tokens)
}

/// Builds PostgreSQL's invalid input syntax error for `numeric`.
fn invalid_numeric_input(input: &str) -> FuncError {
    FuncError::InvalidTextRepresentation(format!(
        "invalid input syntax for type numeric: \"{input}\""
    ))
}

/// Mutable state while matching input against a `to_number` template.
struct NumberTemplateState {
    /// Input characters.
    chars: Vec<char>,
    /// Current input position.
    position: usize,
    /// Whether a negative sign was read.
    negative: bool,
    /// Integer digits read so far.
    integer: String,
    /// Fractional digits read so far.
    fraction: String,
    /// Whether the decimal point has been read.
    decimal_seen: bool,
    /// Whether at least one digit was read.
    saw_digit: bool,
    /// Whether the first digit position has been processed.
    first_digit_seen: bool,
}

impl NumberTemplateState {
    /// Creates parser state for `input`.
    fn new(input: &str) -> Self {
        let chars: Vec<char> = input.chars().collect();
        let mut state = Self {
            chars,
            position: 0,
            negative: false,
            integer: String::new(),
            fraction: String::new(),
            decimal_seen: false,
            saw_digit: false,
            first_digit_seen: false,
        };
        state.skip_whitespace();
        state
    }

    /// Returns the current input character.
    fn peek(&self) -> Option<char> {
        self.chars.get(self.position).copied()
    }

    /// Skips ASCII whitespace at the current position.
    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.position += 1;
        }
    }

    /// Consumes an optional leading or trailing sign.
    fn consume_sign(&mut self, allow_brackets: bool) {
        if let Some(character) = self.peek() {
            match character {
                '-' => {
                    self.negative = true;
                    self.position += 1;
                }
                '+' => {
                    self.position += 1;
                }
                '<' | '(' if allow_brackets => {
                    self.negative = true;
                    self.position += 1;
                }
                _ => {}
            }
        }
    }

    /// Reads one digit for a `9`/`0` template position.
    fn read_digit(&mut self, allow_brackets: bool) {
        if !self.first_digit_seen {
            self.first_digit_seen = true;
            self.consume_sign(allow_brackets);
        }
        if let Some(character) = self.peek() {
            if let Some(digit) = character.to_digit(10) {
                if self.decimal_seen {
                    self.fraction
                        .push(char::from_digit(digit, 10).unwrap_or('0'));
                } else {
                    self.integer
                        .push(char::from_digit(digit, 10).unwrap_or('0'));
                }
                self.saw_digit = true;
                self.position += 1;
            }
        }
    }

    /// Builds the numeric text represented by the parsed digits.
    fn numeric_text(&self) -> String {
        let mut text = String::new();
        if self.negative {
            text.push('-');
        }
        if self.integer.is_empty() {
            text.push('0');
        } else {
            text.push_str(&self.integer);
        }
        if !self.fraction.is_empty() {
            text.push('.');
            text.push_str(&self.fraction);
        }
        text
    }
}

/// Parses `input` against a tokenized `to_number` template.
fn parse_number_template(
    input: &str,
    tokens: &[NumberTemplateToken],
) -> Result<Numeric, FuncError> {
    let has_brackets = tokens.contains(&NumberTemplateToken::Brackets);
    let has_group = tokens.contains(&NumberTemplateToken::Group);
    let mut state = NumberTemplateState::new(input);
    for token in tokens {
        match *token {
            NumberTemplateToken::Digit => state.read_digit(has_brackets),
            NumberTemplateToken::Decimal => {
                if !state.decimal_seen
                    && let Some(character) = state.peek()
                    && (character == '.' || (character == ',' && !has_group))
                {
                    state.decimal_seen = true;
                    state.position += 1;
                }
            }
            NumberTemplateToken::Group => {
                if state.peek() == Some(',') {
                    state.position += 1;
                }
            }
            NumberTemplateToken::Currency => {
                if state.peek().is_some_and(|character| {
                    !matches!(character, '0'..='9' | '.' | ',' | '+' | '-')
                }) {
                    state.position += 1;
                }
            }
            NumberTemplateToken::Sign | NumberTemplateToken::SignAny => {
                state.consume_sign(has_brackets);
                state.first_digit_seen = true;
            }
            NumberTemplateToken::MinusPost => {
                if state.peek() == Some('-') {
                    state.negative = true;
                    state.position += 1;
                }
            }
            NumberTemplateToken::PlusPost => {
                if state.peek() == Some('+') {
                    state.position += 1;
                }
            }
            NumberTemplateToken::Brackets => {
                if matches!(state.peek(), Some('>' | ')')) {
                    state.position += 1;
                }
            }
            NumberTemplateToken::Literal(character) => {
                if matches!(character, '-' | '+') {
                    state.consume_sign(has_brackets);
                    state.first_digit_seen = true;
                } else if state.peek() == Some(character) {
                    state.position += 1;
                }
            }
        }
    }
    if has_brackets && matches!(state.peek(), Some('>' | ')')) {
        state.position += 1;
    }
    state.skip_whitespace();
    if state.position < state.chars.len() || !state.saw_digit {
        return Err(invalid_numeric_input(input));
    }
    let number = state.numeric_text();
    Numeric::parse(&number).map_err(|_| invalid_numeric_input(input))
}

/// `to_number(text, template)`: parses a number using a PostgreSQL numeric
/// template.
///
/// Supports digit positions (`9`, `0`), decimal points (`.`/`D`/`d`),
/// group separators (`,`/`G`/`g`), sign patterns (`-`/`+`/`S`/`SG`/`MI`/`PL`/
/// `PR`), currency markers (`L`), `FM` fill mode and double-quoted literal
/// text. An empty template returns `NULL`, matching PostgreSQL. Mismatched
/// input reports SQLSTATE `22P02`.
fn to_number(args: &[Datum]) -> Result<Datum, FuncError> {
    let input = text_arg(args, 0)?;
    let template = text_arg(args, 1)?;
    if template.is_empty() {
        return Ok(Datum::Null);
    }
    let tokens = tokenize_number_template(template)?;
    let value = parse_number_template(input, &tokens)?;
    Ok(Datum::Numeric(value))
}

/// Month names used by `to_char` and `to_date`.
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Weekday names, Sunday first.
const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Formats a timestamp using a PostgreSQL `to_char` date/time template.
fn format_timestamp_pattern(timestamp: Timestamp, pattern: &str) -> String {
    if !timestamp.is_finite() {
        return timestamp.to_string();
    }
    let date = timestamp.date();
    let (year, month, day) = date.to_ymd();
    let (hour, minute, second, micro) = timestamp.time().hms_micro();
    let weekday = ((date.days_since_unix_epoch() + 4).rem_euclid(7)) as usize;
    let iso_weekday = ((date.days_since_unix_epoch() + 3).rem_euclid(7) + 1) as usize;
    let jan1 = Date::from_ymd(year, 1, 1).unwrap_or(Date::POSTGRES_EPOCH);
    let day_of_year = date.days() - jan1.days() + 1;
    let quarter = (month - 1) / 3 + 1;
    let century = (year - 1).div_euclid(100) + 1;
    let julian = i64::from(date.days()) + 2_451_545;
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    let month_name = MONTH_NAMES[(month - 1) as usize];
    let day_name = DAY_NAMES[weekday];
    let tokens: Vec<(&str, String)> = vec![
        ("YYYY", format!("{year:04}")),
        ("HH24", format!("{hour:02}")),
        ("HH12", format!("{hour12:02}")),
        ("Month", format!("{month_name:<9}")),
        ("MONTH", format!("{:<9}", month_name.to_uppercase())),
        ("Month", format!("{month_name:<9}")),
        ("Day", format!("{day_name:<9}")),
        ("DAY", format!("{:<9}", day_name.to_uppercase())),
        ("Mon", month_name[..3].to_owned()),
        ("MON", month_name[..3].to_uppercase()),
        ("DDD", format!("{day_of_year:03}")),
        ("DD", format!("{day:02}")),
        ("MM", format!("{month:02}")),
        ("MI", format!("{minute:02}")),
        ("SS", format!("{second:02}")),
        ("MS", format!("{:03}", micro / 1_000)),
        ("US", format!("{micro:06}")),
        ("AM", if hour < 12 { "AM" } else { "PM" }.to_owned()),
        ("PM", if hour < 12 { "AM" } else { "PM" }.to_owned()),
        ("am", if hour < 12 { "am" } else { "pm" }.to_owned()),
        ("pm", if hour < 12 { "am" } else { "pm" }.to_owned()),
        ("HH", format!("{hour12:02}")),
        ("YY", format!("{:02}", year.rem_euclid(100))),
        ("Q", quarter.to_string()),
        ("CC", century.to_string()),
        ("J", julian.to_string()),
        ("ID", iso_weekday.to_string()),
        ("D", (weekday + 1).to_string()),
        ("TZ", "UTC".to_owned()),
        ("OF", "+00".to_owned()),
    ];
    let mut out = String::new();
    let mut position = 0;
    while position < pattern.len() {
        let rest = &pattern[position..];
        let mut matched = false;
        for (token, replacement) in &tokens {
            if rest.starts_with(token) {
                out.push_str(replacement);
                position += token.len();
                matched = true;
                break;
            }
        }
        if !matched {
            let character = rest.chars().next().unwrap_or(' ');
            out.push(character);
            position += character.len_utf8();
        }
    }
    out
}

/// `to_char(timestamp, template)`.
fn to_char_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_datum(args, 0)?;
    let pattern = text_arg(args, 1)?;
    Ok(Datum::Text(format_timestamp_pattern(timestamp, pattern)))
}

/// Extracts a timestamp from a date/timestamp/timestamptz datum.
fn timestamp_datum(args: &[Datum], index: usize) -> Result<Timestamp, FuncError> {
    match args.get(index) {
        Some(Datum::Timestamp(value)) => Ok(*value),
        Some(Datum::TimestampTz(value)) => Ok(value.as_timestamp()),
        Some(Datum::Date(value)) => {
            Timestamp::from_date_time(*value, Time::MIDNIGHT).map_err(|_| FuncError::Overflow)
        }
        other => Err(wrong_type("timestamp", other)),
    }
}

/// `to_char(date, template)`.
fn to_char_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_datum(args, 0)?;
    let pattern = text_arg(args, 1)?;
    Ok(Datum::Text(format_timestamp_pattern(timestamp, pattern)))
}

/// `to_char(timestamptz, template)`.
fn to_char_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let timestamp = timestamp_datum(args, 0)?;
    let pattern = text_arg(args, 1)?;
    Ok(Datum::Text(format_timestamp_pattern(timestamp, pattern)))
}

/// `to_char(interval, template)`.
fn to_char_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = match args.first() {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    let pattern = text_arg(args, 1)?;
    let years = interval.months / 12;
    let months = interval.months % 12;
    let days = interval.days;
    let hours = interval.micros / 3_600_000_000;
    let minutes = interval.micros / 60_000_000 % 60;
    let seconds = interval.micros / 1_000_000 % 60;
    let micro = interval.micros % 1_000_000;
    let tokens: Vec<(&str, String)> = vec![
        ("YYYY", format!("{years:04}")),
        ("HH24", format!("{hours:02}")),
        ("HH12", format!("{:02}", hours % 24)),
        ("DD", format!("{days:02}")),
        ("MM", format!("{months:02}")),
        ("MI", format!("{minutes:02}")),
        ("SS", format!("{seconds:02}")),
        ("MS", format!("{:03}", micro / 1_000)),
        ("US", format!("{micro:06}")),
        ("HH", format!("{hours:02}")),
        ("YY", format!("{:02}", years.rem_euclid(100))),
    ];
    let mut out = String::new();
    let mut position = 0;
    while position < pattern.len() {
        let rest = &pattern[position..];
        let mut matched = false;
        for (token, replacement) in &tokens {
            if rest.starts_with(token) {
                out.push_str(replacement);
                position += token.len();
                matched = true;
                break;
            }
        }
        if !matched {
            let character = rest.chars().next().unwrap_or(' ');
            out.push(character);
            position += character.len_utf8();
        }
    }
    Ok(Datum::Text(out))
}

/// Fields extracted by `to_date` and `to_timestamp`.
struct TemplateFields {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    micro: u32,
    day_of_year: Option<u32>,
}

impl Default for TemplateFields {
    fn default() -> Self {
        Self {
            year: 1,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            micro: 0,
            day_of_year: None,
        }
    }
}

/// Reads between `min` and `max` digits from `input` at `position`.
fn take_digits(input: &str, position: usize, min: usize, max: usize) -> Option<(u32, usize)> {
    let bytes = input.as_bytes();
    let mut end = position;
    while end < bytes.len() && end - position < max && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end - position < min {
        return None;
    }
    let value: u32 = input[position..end].parse().ok()?;
    Some((value, end))
}

/// Parses `text` according to a PostgreSQL date/time template.
fn parse_template_fields(input: &str, pattern: &str) -> Result<TemplateFields, FuncError> {
    let mut fields = TemplateFields::default();
    let mut input_pos = 0usize;
    let mut pattern_pos = 0usize;
    while pattern_pos < pattern.len() {
        let rest = &pattern[pattern_pos..];
        if rest.len() >= 2 && rest[..2].eq_ignore_ascii_case("FM") {
            pattern_pos += 2;
            continue;
        }
        let token = [
            "YYYY", "Month", "HH24", "HH12", "DDD", "Mon", "YY", "MM", "DD", "HH", "MI", "SS",
            "MS", "US",
        ]
        .iter()
        .copied()
        .find(|token| rest.len() >= token.len() && rest[..token.len()].eq_ignore_ascii_case(token));
        if let Some(token) = token {
            let upper = token.to_ascii_uppercase();
            match upper.as_str() {
                "YYYY" => {
                    let (value, next) = take_digits(input, input_pos, 4, 4)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.year = value as i32;
                    input_pos = next;
                }
                "YY" => {
                    let (value, next) = take_digits(input, input_pos, 2, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.year = if value < 70 {
                        2000 + value as i32
                    } else {
                        1900 + value as i32
                    };
                    input_pos = next;
                }
                "MM" => {
                    let (value, next) = take_digits(input, input_pos, 1, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.month = value;
                    input_pos = next;
                }
                "DD" => {
                    let (value, next) = take_digits(input, input_pos, 1, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.day = value;
                    input_pos = next;
                }
                "DDD" => {
                    let (value, next) = take_digits(input, input_pos, 1, 3)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.day_of_year = Some(value);
                    input_pos = next;
                }
                "HH24" | "HH12" | "HH" => {
                    let (value, next) = take_digits(input, input_pos, 1, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.hour = value;
                    input_pos = next;
                }
                "MI" => {
                    let (value, next) = take_digits(input, input_pos, 1, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.minute = value;
                    input_pos = next;
                }
                "SS" => {
                    let (value, next) = take_digits(input, input_pos, 1, 2)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.second = value;
                    input_pos = next;
                }
                "MS" => {
                    let (value, next) = take_digits(input, input_pos, 1, 3)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.micro = value * 1_000;
                    input_pos = next;
                }
                "US" => {
                    let (value, next) = take_digits(input, input_pos, 1, 6)
                        .ok_or_else(|| template_error(input, token))?;
                    fields.micro = value;
                    input_pos = next;
                }
                "MON" => {
                    let remaining = &input[input_pos..];
                    let lowered = remaining.to_ascii_lowercase();
                    let index = MONTH_NAMES
                        .iter()
                        .position(|name| lowered.starts_with(&name[..3].to_ascii_lowercase()))
                        .ok_or_else(|| template_error(input, token))?;
                    fields.month = index as u32 + 1;
                    input_pos += if lowered.starts_with(&MONTH_NAMES[index].to_ascii_lowercase()) {
                        MONTH_NAMES[index].len()
                    } else {
                        3
                    };
                }
                "MONTH" => {
                    let remaining = &input[input_pos..];
                    let lowered = remaining.to_ascii_lowercase();
                    let index = MONTH_NAMES
                        .iter()
                        .position(|name| lowered.starts_with(&name.to_ascii_lowercase()))
                        .or_else(|| {
                            MONTH_NAMES.iter().position(|name| {
                                lowered.starts_with(&name[..3].to_ascii_lowercase())
                            })
                        })
                        .ok_or_else(|| template_error(input, token))?;
                    fields.month = index as u32 + 1;
                    let name_len = if lowered.starts_with(&MONTH_NAMES[index].to_ascii_lowercase())
                    {
                        MONTH_NAMES[index].len()
                    } else {
                        3
                    };
                    input_pos += name_len;
                }
                _ => {}
            }
            pattern_pos += token.len();
        } else {
            let character = rest.chars().next().unwrap_or(' ');
            if input[input_pos..].starts_with(character) {
                input_pos += character.len_utf8();
            } else if character != ' ' {
                return Err(template_error(input, &character.to_string()));
            }
            pattern_pos += character.len_utf8();
        }
    }
    Ok(fields)
}

/// Builds a template parse error.
fn template_error(input: &str, token: &str) -> FuncError {
    FuncError::InvalidDatetimeFormat(format!("invalid value for \"{token}\" in \"{input}\""))
}

/// Converts parsed template fields into a calendar date.
fn template_date(fields: &TemplateFields, input: &str) -> Result<Date, FuncError> {
    if let Some(day_of_year) = fields.day_of_year {
        let jan1 = Date::from_ymd(fields.year, 1, 1).map_err(|_| date_out_of_range(input))?;
        return jan1
            .add_days(day_of_year as i32 - 1)
            .map_err(|_| date_out_of_range(input));
    }
    Date::from_ymd(fields.year, fields.month, fields.day).map_err(|_| date_out_of_range(input))
}

/// Builds PostgreSQL's date/time field out-of-range error.
fn date_out_of_range(input: &str) -> FuncError {
    FuncError::DateTimeFieldOutOfRange(format!("date/time field value out of range: \"{input}\""))
}

/// `to_date(text, template)`.
fn to_date(args: &[Datum]) -> Result<Datum, FuncError> {
    let input = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let fields = parse_template_fields(input, pattern)?;
    template_date(&fields, input).map(Datum::Date)
}

/// `to_timestamp(text, template)`.
fn to_timestamp_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let input = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let fields = parse_template_fields(input, pattern)?;
    let date = template_date(&fields, input)?;
    let time = Time::from_hms_micro(fields.hour, fields.minute, fields.second, fields.micro)
        .map_err(|_| date_out_of_range(input))?;
    let timestamp = Timestamp::from_date_time(date, time).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::TimestampTz(TimestampTz::from_micros(
        timestamp.micros(),
    )))
}

/// `to_timestamp(double precision)`: seconds since the Unix epoch.
fn to_timestamp_epoch(args: &[Datum]) -> Result<Datum, FuncError> {
    let seconds = match args.first() {
        Some(Datum::Float8(value)) => *value,
        Some(Datum::Float4(value)) => f64::from(*value),
        Some(Datum::Numeric(value)) => value.to_string().parse().unwrap_or(f64::NAN),
        Some(Datum::Int4(value)) => f64::from(*value),
        Some(Datum::Int8(value)) => *value as f64,
        other => return Err(wrong_type("double precision", other)),
    };
    if !seconds.is_finite() {
        return Err(FuncError::Overflow);
    }
    let micros = (seconds * 1_000_000.0).round() - 946_684_800.0 * 1_000_000.0;
    let micros = i64::try_from(micros as i128).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::TimestampTz(TimestampTz::from_micros(micros)))
}

/// `pg_typeof(any)`: the SQL name of the argument type.
fn pg_typeof(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = match args.first() {
        None | Some(Datum::Null) => "unknown".to_owned(),
        Some(Datum::Array(items)) => match array_element_type(items) {
            Some(element) => format!("{}[]", crate::type_name(element.type_oid())),
            None => "unknown".to_owned(),
        },
        Some(value) => crate::type_name(value.type_oid()).to_owned(),
    };
    Ok(Datum::Text(name))
}

/// Finds the first non-null leaf of a possibly nested array.
fn array_element_type(items: &[Datum]) -> Option<&Datum> {
    for item in items {
        match item {
            Datum::Array(inner) => {
                if let Some(found) = array_element_type(inner) {
                    return Some(found);
                }
            }
            Datum::Null => {}
            other => return Some(other),
        }
    }
    None
}

/// `num_nulls(any, ...)`.
fn num_nulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = args.iter().filter(|value| value.is_null()).count();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `num_nonnulls(any, ...)`.
fn num_nonnulls(args: &[Datum]) -> Result<Datum, FuncError> {
    let count = args.iter().filter(|value| !value.is_null()).count();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// `generate_series(start, stop [, step])`.
///
/// The registry has no row protocol, so the whole series is returned as an
/// `int4[]`.
fn generate_series(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = i64::from(int4_arg(args, 0)?);
    let stop = i64::from(int4_arg(args, 1)?);
    let step = match args.get(2) {
        None => 1,
        Some(Datum::Int4(step)) => i64::from(*step),
        Some(Datum::Null) => return Ok(Datum::Null),
        Some(other) => return Err(wrong_type("integer", Some(other))),
    };
    if step == 0 {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let mut values = Vec::new();
    let mut current = start;
    while (step > 0 && current <= stop) || (step < 0 && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::Int4(current as i32));
        match current.checked_add(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(Datum::Array(values))
}

/// `generate_series(bigint, bigint [, bigint])`.
fn generate_series_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = match args.first() {
        Some(Datum::Int8(value)) => *value,
        Some(Datum::Int4(value)) => i64::from(*value),
        Some(Datum::Int2(value)) => i64::from(*value),
        other => return Err(wrong_type("bigint", other)),
    };
    let stop = match args.get(1) {
        Some(Datum::Int8(value)) => *value,
        Some(Datum::Int4(value)) => i64::from(*value),
        Some(Datum::Int2(value)) => i64::from(*value),
        other => return Err(wrong_type("bigint", other)),
    };
    let step = match args.get(2) {
        None => 1,
        Some(Datum::Int8(value)) => *value,
        Some(Datum::Int4(value)) => i64::from(*value),
        Some(Datum::Int2(value)) => i64::from(*value),
        Some(other) => return Err(wrong_type("bigint", Some(other))),
    };
    if step == 0 {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let mut values = Vec::new();
    let mut current = start;
    while (step > 0 && current <= stop) || (step < 0 && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::Int8(current));
        match current.checked_add(step) {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(Datum::Array(values))
}

/// `generate_series(numeric, numeric [, numeric])`.
fn generate_series_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = match args.first() {
        Some(Datum::Numeric(value)) => value.clone(),
        other => return Err(wrong_type("numeric", other)),
    };
    let stop = match args.get(1) {
        Some(Datum::Numeric(value)) => value.clone(),
        other => return Err(wrong_type("numeric", other)),
    };
    let step = match args.get(2) {
        None => Numeric::from_i64(1),
        Some(Datum::Numeric(value)) => value.clone(),
        Some(other) => return Err(wrong_type("numeric", Some(other))),
    };
    if step.is_zero() {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let positive = step.signum() > 0;
    let mut values = Vec::new();
    let mut current = start;
    while (positive && current <= stop) || (!positive && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::Numeric(current.clone()));
        let next = current.checked_add(&step).map_err(|_| FuncError::Overflow)?;
        if next == current {
            break;
        }
        current = next;
    }
    Ok(Datum::Array(values))
}

/// Returns the sign of an interval, comparing months, then days, then
/// microseconds as PostgreSQL's `interval_cmp` does.
fn interval_sign(interval: Interval) -> i32 {
    if interval.months != 0 {
        interval.months.signum()
    } else if interval.days != 0 {
        interval.days.signum()
    } else if interval.micros != 0 {
        if interval.micros < 0 { -1 } else { 1 }
    } else {
        0
    }
}

/// `generate_series(timestamp, timestamp, interval)`.
fn generate_series_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = match args.first() {
        Some(Datum::Timestamp(value)) => *value,
        other => return Err(wrong_type("timestamp", other)),
    };
    let stop = match args.get(1) {
        Some(Datum::Timestamp(value)) => *value,
        other => return Err(wrong_type("timestamp", other)),
    };
    let step = match args.get(2) {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    let sign = interval_sign(step);
    if sign == 0 {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let positive = sign > 0;
    let mut values = Vec::new();
    let mut current = start;
    while (positive && current <= stop) || (!positive && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::Timestamp(current));
        let next = current.add_interval(step).map_err(|error| match error {
            rusty_types::TypeError::OutOfRange(_) => {
                FuncError::InvalidArgument("timestamp out of range".into())
            }
            _ => FuncError::Overflow,
        })?;
        if next == current {
            break;
        }
        current = next;
    }
    Ok(Datum::Array(values))
}

/// `generate_series(timestamptz, timestamptz, interval)`.
fn generate_series_timestamptz(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = match args.first() {
        Some(Datum::TimestampTz(value)) => *value,
        other => return Err(wrong_type("timestamp with time zone", other)),
    };
    let stop = match args.get(1) {
        Some(Datum::TimestampTz(value)) => *value,
        other => return Err(wrong_type("timestamp with time zone", other)),
    };
    let step = match args.get(2) {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    let sign = interval_sign(step);
    if sign == 0 {
        return Err(FuncError::InvalidArgument(
            "step size cannot equal zero".into(),
        ));
    }
    let positive = sign > 0;
    let mut values = Vec::new();
    let mut current = start;
    while (positive && current <= stop) || (!positive && current >= stop) {
        if values.len() >= MAX_SERIES {
            return Err(FuncError::InvalidArgument(
                "generate_series result is too large".into(),
            ));
        }
        values.push(Datum::TimestampTz(current));
        let next = current
            .as_timestamp()
            .add_interval(step)
            .map_err(|error| match error {
                rusty_types::TypeError::OutOfRange(_) => {
                    FuncError::InvalidArgument("timestamp out of range".into())
                }
                _ => FuncError::Overflow,
            })?;
        let next = TimestampTz::from_micros(next.micros());
        if next == current {
            break;
        }
        current = next;
    }
    Ok(Datum::Array(values))
}

/// Returns the next uniformly distributed value in `[0, 1)`.
fn next_random_unit() -> f64 {
    let mut guard = RANDOM_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let state = guard.get_or_insert_with(initial_seed);
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let value = *state >> 11;
    value as f64 / (1_u64 << 53) as f64
}

/// Seeds the generator from the clock on first use.
fn initial_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    (nanos ^ 0x9E37_79B9_7F4A_7C15) | 1
}

/// `random()`: a `float8` in `[0, 1)`.
fn random(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(next_random_unit()))
}

/// `random_normal()`: a standard normal `float8` using the Box-Muller
/// transform.
fn random_normal(_: &[Datum]) -> Result<Datum, FuncError> {
    let first = next_random_unit().max(f64::MIN_POSITIVE);
    let second = next_random_unit();
    let value = (-2.0 * first.ln()).sqrt() * (2.0 * PI * second).cos();
    Ok(Datum::Float8(value))
}

/// `setseed(float8)`: seeds the generator, making `random()` reproducible.
fn setseed(args: &[Datum]) -> Result<Datum, FuncError> {
    let seed = match args.first() {
        Some(Datum::Float8(value)) => *value,
        Some(Datum::Int4(value)) => f64::from(*value),
        other => return Err(wrong_type("double precision", other)),
    };
    if !seed.is_finite() {
        return Err(FuncError::InvalidArgument(
            "setseed parameter must be finite".into(),
        ));
    }
    let bits = seed.to_bits() ^ 0x9E37_79B9_7F4A_7C15;
    let mut guard = RANDOM_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(if bits == 0 { 1 } else { bits });
    Ok(Datum::Null)
}

/// Seconds between the Unix epoch and the PostgreSQL epoch
/// (2000-01-01 00:00:00 UTC).
const UNIX_TO_POSTGRES_SECONDS: i64 = 946_684_800;

/// Microseconds in one day.
const MICROS_PER_DAY: i128 = 86_400_000_000;

/// How often sleeping functions poll the cancellation flag.
const SLEEP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// The error returned when a sleeping function is interrupted by cancellation.
fn cancelled_error() -> FuncError {
    FuncError::Runtime {
        sqlstate: "57014",
        message: "canceling statement due to user request".to_owned(),
    }
}

/// Sleeps for `duration`, checking the cancellation flag between short slices.
fn sleep_duration(duration: Duration) -> Result<(), FuncError> {
    let started = Instant::now();
    loop {
        if crate::is_cancelled() {
            return Err(cancelled_error());
        }
        let elapsed = started.elapsed();
        if elapsed >= duration {
            return Ok(());
        }
        std::thread::sleep((duration - elapsed).min(SLEEP_POLL_INTERVAL));
    }
}

/// Sleeps for the given number of microseconds and returns when interrupted.
fn sleep_micros(micros: u64) -> Result<(), FuncError> {
    sleep_duration(Duration::from_micros(micros))
}

/// The current instant in microseconds since the PostgreSQL epoch.
fn current_timestamp_micros() -> Result<i64, FuncError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| FuncError::InvalidArgument("system time is before 1970".into()))?;
    let unix_micros = i64::try_from(now.as_micros()).map_err(|_| FuncError::Overflow)?;
    unix_micros
        .checked_sub(UNIX_TO_POSTGRES_SECONDS * 1_000_000)
        .ok_or(FuncError::Overflow)
}

/// `pg_sleep(seconds)`: sleeps for the given number of seconds.
fn pg_sleep(args: &[Datum]) -> Result<Datum, FuncError> {
    let seconds = match args.first() {
        Some(Datum::Float8(value)) => *value,
        Some(Datum::Float4(value)) => f64::from(*value),
        Some(Datum::Int4(value)) => f64::from(*value),
        Some(Datum::Int8(value)) => *value as f64,
        Some(Datum::Numeric(value)) => value.to_string().parse().unwrap_or(f64::NAN),
        other => return Err(wrong_type("double precision", other)),
    };
    if seconds.is_nan() || seconds < 0.0 {
        return Err(FuncError::InvalidArgument(
            "cannot sleep negative duration".into(),
        ));
    }
    if !seconds.is_finite() {
        return Err(FuncError::InvalidArgument(
            "cannot sleep infinite duration".into(),
        ));
    }
    let duration = Duration::try_from_secs_f64(seconds)
        .map_err(|_| FuncError::InvalidArgument("sleep duration is out of range".into()))?;
    sleep_duration(duration)?;
    Ok(Datum::Null)
}

/// `pg_sleep_for(interval)`: sleeps for the given interval.
///
/// PostgreSQL treats a month as 30 days and a day as 24 hours when converting
/// an interval to a sleep duration.
fn pg_sleep_for(args: &[Datum]) -> Result<Datum, FuncError> {
    let interval = match args.first() {
        Some(Datum::Interval(value)) => *value,
        other => return Err(wrong_type("interval", other)),
    };
    if !interval.is_finite() {
        return Err(FuncError::InvalidArgument(
            "cannot sleep infinite duration".into(),
        ));
    }
    let total_micros = i128::from(interval.months) * 30 * MICROS_PER_DAY
        + i128::from(interval.days) * MICROS_PER_DAY
        + i128::from(interval.micros);
    if total_micros < 0 {
        return Err(FuncError::InvalidArgument(
            "cannot sleep negative duration".into(),
        ));
    }
    let micros = u64::try_from(total_micros).map_err(|_| FuncError::Overflow)?;
    sleep_micros(micros)?;
    Ok(Datum::Null)
}

/// `pg_sleep_until(timestamptz)`: sleeps until the given instant.
fn pg_sleep_until(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = match args.first() {
        Some(Datum::TimestampTz(value)) => *value,
        Some(Datum::Timestamp(value)) => TimestampTz::from_micros(value.micros()),
        other => return Err(wrong_type("timestamp with time zone", other)),
    };
    if target.micros() == TimestampTz::NEG_INFINITY.micros() {
        return Ok(Datum::Null);
    }
    if !target.is_finite() {
        return Err(FuncError::InvalidArgument(
            "cannot sleep until infinity".into(),
        ));
    }
    let now = current_timestamp_micros()?;
    if target.micros() <= now {
        return Ok(Datum::Null);
    }
    let micros = (target.micros() - now) as u64;
    sleep_micros(micros)?;
    Ok(Datum::Null)
}

/// The privilege characters in PostgreSQL's `ACL_ALL_RIGHTS_STR` order,
/// paired with the case-insensitive privilege names accepted by
/// `makeaclitem`.
const ACL_PRIVILEGES: &[(&str, char)] = &[
    ("INSERT", 'a'),
    ("SELECT", 'r'),
    ("UPDATE", 'w'),
    ("DELETE", 'd'),
    ("TRUNCATE", 'D'),
    ("REFERENCES", 'x'),
    ("TRIGGER", 't'),
    ("EXECUTE", 'X'),
    ("USAGE", 'U'),
    ("CREATE", 'C'),
    ("TEMP", 'T'),
    ("TEMPORARY", 'T'),
    ("CONNECT", 'c'),
    ("SET", 's'),
    ("ALTER SYSTEM", 'A'),
    ("MAINTAIN", 'm'),
];

/// Parses the privilege list accepted by `makeaclitem`, returning the set of
/// privilege characters in output order.
fn parse_acl_privileges(input: &str) -> Result<Vec<char>, FuncError> {
    let mut selected: Vec<char> = Vec::new();
    for raw in input.split(',') {
        let name = raw.trim();
        let found = ACL_PRIVILEGES
            .iter()
            .find(|(privilege, _)| privilege.eq_ignore_ascii_case(name))
            .map(|(_, character)| *character);
        let Some(character) = found else {
            return Err(FuncError::InvalidArgument(format!(
                "unrecognized privilege type: \"{name}\""
            )));
        };
        if !selected.contains(&character) {
            selected.push(character);
        }
    }
    selected.sort_by_key(|character| {
        ACL_PRIVILEGES
            .iter()
            .position(|(_, candidate)| candidate == character)
            .unwrap_or(usize::MAX)
    });
    Ok(selected)
}

/// Extracts an `oid` argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        other => Err(wrong_type("oid", other)),
    }
}

/// Extracts a boolean argument.
fn bool_arg(args: &[Datum], index: usize) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        other => Err(wrong_type("boolean", other)),
    }
}

/// `makeaclitem(grantee oid, grantor oid, privileges text, grant_option bool)`.
///
/// The registry has no role catalog or `aclitem` datum, so the result is the
/// textual `grantee=privs/grantor` form with numeric OIDs (an empty grantee
/// name denotes PUBLIC, OID 0), matching `aclitemout` when no role names can
/// be resolved.
fn makeaclitem(args: &[Datum]) -> Result<Datum, FuncError> {
    let grantee = oid_arg(args, 0)?;
    let grantor = oid_arg(args, 1)?;
    let privileges = parse_acl_privileges(text_arg(args, 2)?)?;
    let grant_option = bool_arg(args, 3)?;
    let grantee_text = if grantee == 0 {
        String::new()
    } else {
        grantee.to_string()
    };
    let mut privileges_text = String::new();
    for character in privileges {
        privileges_text.push(character);
        if grant_option {
            privileges_text.push('*');
        }
    }
    Ok(Datum::Text(format!(
        "{grantee_text}={privileges_text}/{grantor}"
    )))
}

/// `mxid_age(xid)` / `mxid_age(xid8)`.
///
/// PostgreSQL computes the age of a multixact ID against the current next
/// multixact ID. The registry has no multixact state, so the deterministic
/// answer is 0.
fn mxid_age(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Xid(_) | Datum::Xid8(_)) => Ok(Datum::Int4(0)),
        other => Err(wrong_type("xid", other)),
    }
}
