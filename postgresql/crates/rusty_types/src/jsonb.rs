//! Binary-normalized JSON (`jsonb`) and PostgreSQL JSON operators.
//!
//! [`Jsonb`] wraps a canonical [`JsonValue`]: object keys are sorted and
//! deduplicated (last value wins), numbers are normalized, and no insignificant
//! whitespace remains. Equality and ordering are structural and follow
//! PostgreSQL's jsonb precedence:
//! `Object > Array > String > Number > Boolean > Null`.
//!
//! Operator-style helpers return `Option` where SQL would return `NULL`:
//! `None` means SQL `NULL`, while `Some(Jsonb(JsonValue::Null))` is the JSON
//! `null` value. Text extraction (`->>`, `#>>`) also returns `None` for JSON
//! `null`, matching PostgreSQL.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::datum::Datum;
use crate::json::{JsonError, JsonValue};

/// A canonical JSON value with `jsonb` semantics.
#[derive(Clone, Debug)]
pub struct Jsonb(JsonValue);

impl Jsonb {
    /// Parses text JSON and normalizes it.
    ///
    /// # Errors
    ///
    /// Returns a [`JsonError`] for invalid JSON, excessive nesting, or a
    /// number whose exponent cannot be represented.
    pub fn parse(input: &str) -> Result<Self, JsonError> {
        let value = JsonValue::parse(input)?;
        Self::from_value(value)
    }

    /// Normalizes an already parsed JSON value.
    ///
    /// # Errors
    ///
    /// Returns [`JsonError::Unsupported`] when a number exponent cannot be
    /// represented.
    pub fn from_value(value: JsonValue) -> Result<Self, JsonError> {
        Ok(Self(canonicalize(value)?))
    }

    /// Returns the canonical JSON value.
    pub fn as_value(&self) -> &JsonValue {
        &self.0
    }

    /// Consumes this value and returns the canonical JSON value.
    pub fn into_value(self) -> JsonValue {
        self.0
    }

    /// Implements `->` with a text key.
    ///
    /// Returns `None` for a missing key or when this is not an object. A
    /// present JSON `null` is returned as `Some(Jsonb(JsonValue::Null))`.
    pub fn get(&self, key: &str) -> Option<Self> {
        match &self.0 {
            JsonValue::Object(entries) => entries
                .iter()
                .find(|(entry_key, _)| entry_key == key)
                .map(|(_, value)| Self(value.clone())),
            _ => None,
        }
    }

    /// Implements `->` with an integer array index.
    ///
    /// Negative indexes count from the end. Returns `None` when this is not
    /// an array or the index is out of bounds.
    pub fn get_index(&self, index: i64) -> Option<Self> {
        match &self.0 {
            JsonValue::Array(items) => resolve_index(index, items.len())
                .and_then(|position| items.get(position))
                .map(|value| Self(value.clone())),
            _ => None,
        }
    }

    /// Implements `#>` with a text path.
    ///
    /// Path elements select object keys or array indexes. Returns `None`
    /// when any step is missing.
    pub fn get_path(&self, path: &[&str]) -> Option<Self> {
        get_path_value(&self.0, path).map(|value| Self(value.clone()))
    }

    /// Implements `->>` with a text key.
    ///
    /// Returns `None` for a missing key, a non-object, or a JSON `null`.
    pub fn get_text(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|value| value.text())
    }

    /// Implements `->>` with an integer array index.
    ///
    /// Returns `None` for an invalid index or a JSON `null`.
    pub fn get_index_text(&self, index: i64) -> Option<String> {
        self.get_index(index).and_then(|value| value.text())
    }

    /// Implements `#>>` with a text path.
    ///
    /// Returns `None` when the path is missing or ends at a JSON `null`.
    pub fn get_path_text(&self, path: &[&str]) -> Option<String> {
        self.get_path(path).and_then(|value| value.text())
    }

    /// Implements the `?` operator: a key exists in an object, or a string
    /// element exists in an array.
    pub fn exists(&self, key: &str) -> bool {
        match &self.0 {
            JsonValue::Object(entries) => entries.iter().any(|(entry_key, _)| entry_key == key),
            JsonValue::Array(items) => items
                .iter()
                .any(|item| matches!(item, JsonValue::String(text) if text == key)),
            _ => false,
        }
    }

    /// Implements `?|`: at least one of `keys` exists.
    pub fn exists_any(&self, keys: &[&str]) -> bool {
        keys.iter().any(|key| self.exists(key))
    }

    /// Implements `?&`: all of `keys` exist.
    pub fn exists_all(&self, keys: &[&str]) -> bool {
        keys.iter().all(|key| self.exists(key))
    }

    /// Implements `@>`: containment.
    pub fn contains(&self, other: &Self) -> bool {
        contains_value(&self.0, &other.0)
    }

    /// Implements `<@`: reverse containment.
    pub fn contained_by(&self, other: &Self) -> bool {
        other.contains(self)
    }

    /// Implements `||`: concatenation.
    ///
    /// Objects merge with the right side winning duplicate keys, arrays
    /// concatenate, and any other combination is wrapped in an array.
    pub fn concat(&self, other: &Self) -> Self {
        let value = match (&self.0, &other.0) {
            (JsonValue::Object(left), JsonValue::Object(right)) => {
                let mut entries = left.clone();
                for (key, value) in right {
                    match entries.iter_mut().find(|(entry_key, _)| entry_key == key) {
                        Some((_, entry_value)) => *entry_value = value.clone(),
                        None => entries.push((key.clone(), value.clone())),
                    }
                }
                canonical_object(entries)
            }
            (JsonValue::Array(left), JsonValue::Array(right)) => {
                let mut items = left.clone();
                items.extend(right.iter().cloned());
                JsonValue::Array(items)
            }
            (JsonValue::Array(left), value) => {
                let mut items = left.clone();
                items.push(value.clone());
                JsonValue::Array(items)
            }
            (value, JsonValue::Array(right)) => {
                let mut items = Vec::with_capacity(right.len() + 1);
                items.push(value.clone());
                items.extend(right.iter().cloned());
                JsonValue::Array(items)
            }
            (left, right) => JsonValue::Array(vec![left.clone(), right.clone()]),
        };
        Self(value)
    }

    /// Implements `-` with a text key: removes the key from an object.
    ///
    /// Other values are returned unchanged.
    pub fn delete_key(&self, key: &str) -> Self {
        match &self.0 {
            JsonValue::Object(entries) => {
                let mut entries = entries.clone();
                entries.retain(|(entry_key, _)| entry_key != key);
                Self(JsonValue::Object(entries))
            }
            _ => self.clone(),
        }
    }

    /// Implements `-` with an integer index: removes an array element.
    ///
    /// Negative indexes count from the end. Out-of-range indexes and non-array
    /// values are returned unchanged.
    pub fn delete_index(&self, index: i64) -> Self {
        match &self.0 {
            JsonValue::Array(items) => {
                let mut items = items.clone();
                if let Some(position) = resolve_index(index, items.len()) {
                    items.remove(position);
                }
                Self(JsonValue::Array(items))
            }
            _ => self.clone(),
        }
    }

    /// Implements `#-`: removes the value at a text path.
    ///
    /// Missing paths and non-container steps leave the value unchanged.
    pub fn delete_path(&self, path: &[&str]) -> Self {
        Self(delete_path_value(self.0.clone(), path))
    }

    /// Implements `jsonb_typeof`.
    pub fn type_of(&self) -> &'static str {
        self.0.type_name()
    }

    /// Implements `jsonb_array_length`.
    ///
    /// Returns `None` when this is not an array.
    pub fn array_length(&self) -> Option<usize> {
        match &self.0 {
            JsonValue::Array(items) => Some(items.len()),
            _ => None,
        }
    }

    /// Implements `jsonb_object_keys`.
    ///
    /// Returns the keys in canonical order, or an empty vector for non-objects.
    pub fn object_keys(&self) -> Vec<&str> {
        match &self.0 {
            JsonValue::Object(entries) => entries.iter().map(|(key, _)| key.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    /// Implements `jsonb_each`, returning key/value pairs.
    ///
    /// Returns an empty vector for non-objects.
    pub fn each(&self) -> Vec<(&str, &JsonValue)> {
        match &self.0 {
            JsonValue::Object(entries) => entries
                .iter()
                .map(|(key, value)| (key.as_str(), value))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Implements `jsonb_array_elements`.
    ///
    /// Returns an empty vector for non-arrays.
    pub fn array_elements(&self) -> Vec<&JsonValue> {
        match &self.0 {
            JsonValue::Array(items) => items.iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Implements `jsonb_strip_nulls`: removes object fields whose value is
    /// JSON `null`, recursively. Array elements are left untouched.
    pub fn strip_nulls(&self) -> Self {
        Self(strip_nulls_value(self.0.clone()))
    }

    /// Returns the text form of this value for `->>` style extraction.
    ///
    /// Strings are returned unquoted; numbers, booleans, arrays, and objects
    /// are returned as JSON text; JSON `null` yields `None`.
    fn text(&self) -> Option<String> {
        value_text(&self.0)
    }
}

impl fmt::Display for Jsonb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render_jsonb(&self.0, f)
    }
}

/// Renders a value the way PostgreSQL prints `jsonb`: a space after every
/// comma and colon, with no other whitespace.
fn render_jsonb(value: &JsonValue, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match value {
        JsonValue::Array(items) => {
            f.write_str("[")?;
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    f.write_str(", ")?;
                }
                render_jsonb(item, f)?;
            }
            f.write_str("]")
        }
        JsonValue::Object(entries) => {
            f.write_str("{")?;
            for (index, (key, item)) in entries.iter().enumerate() {
                if index != 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{}: ", JsonValue::String(key.clone()))?;
                render_jsonb(item, f)?;
            }
            f.write_str("}")
        }
        other => write!(f, "{other}"),
    }
}

impl FromStr for Jsonb {
    type Err = JsonError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl PartialEq for Jsonb {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Jsonb {}

impl PartialOrd for Jsonb {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Jsonb {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_values(&self.0, &other.0)
    }
}

/// Parses a PostgreSQL array-literal path such as `{a,b,0}`.
///
/// Elements may be double-quoted and may contain backslash escapes.
///
/// # Errors
///
/// Returns [`JsonError::Parse`] when the path is not enclosed in braces or has
/// an unterminated quote or escape.
pub fn parse_path(input: &str) -> Result<Vec<String>, JsonError> {
    let text = input.trim();
    if text.len() < 2 || !text.starts_with('{') || !text.ends_with('}') {
        return Err(JsonError::Parse {
            position: 0,
            message: "path must be enclosed in braces".to_owned(),
        });
    }
    let inner = &text[1..text.len() - 1];
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut elements = Vec::new();
    let mut current = String::new();
    let mut characters = inner.chars().peekable();
    let mut quoted = false;
    while let Some(character) = characters.next() {
        if quoted {
            match character {
                '\\' => match characters.next() {
                    Some(escaped) => current.push(escaped),
                    None => {
                        return Err(JsonError::Parse {
                            position: text.len(),
                            message: "trailing backslash in path element".to_owned(),
                        });
                    }
                },
                '"' => quoted = false,
                character => current.push(character),
            }
        } else {
            match character {
                '"' => quoted = true,
                ',' => elements.push(std::mem::take(&mut current)),
                character => current.push(character),
            }
        }
    }
    if quoted {
        return Err(JsonError::Parse {
            position: text.len(),
            message: "unterminated quoted path element".to_owned(),
        });
    }
    elements.push(current);
    Ok(elements)
}

/// Converts a core [`Datum`] into a `jsonb` value.
///
/// Numeric and boolean values become JSON scalars, text becomes a JSON string,
/// temporal values and bytea become strings, arrays become JSON arrays, and
/// existing JSON text is parsed. Non-finite floats become the strings `NaN`,
/// `Infinity`, or `-Infinity`, since JSON has no such numbers.
///
/// # Errors
///
/// Returns a [`JsonError`] when stored JSON text is invalid or a number cannot
/// be normalized.
pub fn to_jsonb(datum: &Datum) -> Result<Jsonb, JsonError> {
    let value = match datum {
        Datum::Null => JsonValue::Null,
        Datum::Bool(value) => JsonValue::Bool(*value),
        Datum::Int2(value) => JsonValue::Number(value.to_string()),
        Datum::Int4(value) => JsonValue::Number(value.to_string()),
        Datum::Int8(value) => JsonValue::Number(value.to_string()),
        Datum::Oid(value) => JsonValue::Number(value.to_string()),
        Datum::Float4(value) => float_value(f64::from(*value), value.to_string()),
        Datum::Float8(value) => float_value(*value, value.to_string()),
        Datum::Numeric(value) => JsonValue::Number(value.to_string()),
        Datum::Text(value) => JsonValue::String(value.clone()),
        Datum::Bytea(value) => JsonValue::String(bytea_text(value)),
        Datum::Date(value) => JsonValue::String(value.to_string()),
        Datum::Time(value) => JsonValue::String(value.to_string()),
        Datum::TimeTz(value) => JsonValue::String(value.to_string()),
        Datum::Timestamp(value) => JsonValue::String(value.to_string()),
        Datum::TimestampTz(value) => JsonValue::String(value.to_string()),
        Datum::Interval(value) => JsonValue::String(value.to_string()),
        Datum::Json(text) | Datum::Jsonb(text) => JsonValue::parse(text)?,
        Datum::JsonPath(value) => JsonValue::String(value.to_string()),
        Datum::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(to_jsonb(item)?.into_value());
            }
            JsonValue::Array(values)
        }
        Datum::Range(value) => JsonValue::String(value.to_string()),
        Datum::Multirange(value) => JsonValue::String(value.to_string()),
        Datum::Uuid(value) => JsonValue::String(value.to_string()),
        Datum::Inet(value) => JsonValue::String(value.to_string()),
        Datum::Cidr(value) => JsonValue::String(value.to_string()),
        Datum::MacAddr(value) => JsonValue::String(value.to_string()),
        Datum::TsVector(value) => JsonValue::String(value.to_string()),
        Datum::TsQuery(value) => JsonValue::String(value.to_string()),
        Datum::Money(value) => JsonValue::Number(value.to_numeric().to_string()),
        Datum::Xml(value) => JsonValue::String(value.to_string()),
        Datum::Tid(value) => JsonValue::String(value.to_string()),
        Datum::Xid(value) => JsonValue::Number(value.0.to_string()),
        Datum::Xid8(value) => JsonValue::Number(value.0.to_string()),
        Datum::Cid(value) => JsonValue::Number(value.0.to_string()),
        Datum::OidVector(value) => JsonValue::Array(
            value
                .0
                .iter()
                .map(|oid| JsonValue::Number(oid.to_string()))
                .collect(),
        ),
        Datum::Int2Vector(value) => JsonValue::Array(
            value
                .0
                .iter()
                .map(|item| JsonValue::Number(item.to_string()))
                .collect(),
        ),
        Datum::PgLsn(value) => JsonValue::String(value.to_string()),
        Datum::RegClass(value) => JsonValue::Number(value.0.to_string()),
        Datum::RegType(value) => JsonValue::Number(value.0.to_string()),
        Datum::RegProc(value) => JsonValue::Number(value.0.to_string()),
        Datum::RegNamespace(value) => JsonValue::Number(value.0.to_string()),
        Datum::RegRole(value) => JsonValue::Number(value.0.to_string()),
        Datum::Enum { label, .. } => JsonValue::String(label.clone()),
        Datum::Bit(value) | Datum::VarBit(value) => JsonValue::String(value.to_string()),
        Datum::MacAddr8(value) => JsonValue::String(value.to_string()),
        Datum::Point(value) => JsonValue::String(value.to_string()),
        Datum::Line(value) => JsonValue::String(value.to_string()),
        Datum::LineSegment(value) => JsonValue::String(value.to_string()),
        Datum::Box(value) => JsonValue::String(value.to_string()),
        Datum::Path(value) => JsonValue::String(value.to_string()),
        Datum::Polygon(value) => JsonValue::String(value.to_string()),
        Datum::Circle(value) => JsonValue::String(value.to_string()),
    };
    Jsonb::from_value(value)
}

/// Formats a float as a JSON number, or a string for non-finite values.
fn float_value(value: f64, text: String) -> JsonValue {
    if value.is_nan() {
        JsonValue::String("NaN".to_owned())
    } else if value.is_infinite() {
        JsonValue::String(if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        })
    } else {
        JsonValue::Number(text)
    }
}

/// Formats bytea as PostgreSQL's hex text.
fn bytea_text(bytes: &[u8]) -> String {
    let mut text = String::from("\\x");
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Normalizes a parsed value.
fn canonicalize(value: JsonValue) -> Result<JsonValue, JsonError> {
    match value {
        JsonValue::Number(text) => {
            let decimal = Decimal::parse(&text).ok_or(JsonError::Unsupported)?;
            Ok(JsonValue::Number(decimal.to_text()))
        }
        JsonValue::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(canonicalize(item)?);
            }
            Ok(JsonValue::Array(values))
        }
        JsonValue::Object(entries) => {
            let mut values = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                values.push((key, canonicalize(value)?));
            }
            Ok(canonical_object(values))
        }
        other => Ok(other),
    }
}

/// Sorts object entries by key and removes duplicates, keeping the last value.
fn canonical_object(mut entries: Vec<(String, JsonValue)>) -> JsonValue {
    entries.sort_by(|left, right| compare_strings(&left.0, &right.0));
    let mut result: Vec<(String, JsonValue)> = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        match result.last_mut() {
            Some((last_key, last_value)) if *last_key == key => *last_value = value,
            _ => result.push((key, value)),
        }
    }
    JsonValue::Object(result)
}

/// Compares strings the way PostgreSQL compares jsonb strings: length first,
/// then bytes.
fn compare_strings(left: &str, right: &str) -> Ordering {
    left.len()
        .cmp(&right.len())
        .then_with(|| left.as_bytes().cmp(right.as_bytes()))
}

/// Returns the jsonb ordering rank of a value.
fn type_rank(value: &JsonValue) -> u8 {
    match value {
        JsonValue::Null => 0,
        JsonValue::Bool(_) => 1,
        JsonValue::Number(_) => 2,
        JsonValue::String(_) => 3,
        JsonValue::Array(_) => 4,
        JsonValue::Object(_) => 5,
    }
}

/// Compares two JSON values using jsonb ordering.
fn compare_values(left: &JsonValue, right: &JsonValue) -> Ordering {
    match type_rank(left).cmp(&type_rank(right)) {
        Ordering::Equal => {}
        ordering => return ordering,
    }
    match (left, right) {
        (JsonValue::Null, JsonValue::Null) => Ordering::Equal,
        (JsonValue::Bool(left), JsonValue::Bool(right)) => left.cmp(right),
        (JsonValue::Number(left), JsonValue::Number(right)) => compare_numbers(left, right),
        (JsonValue::String(left), JsonValue::String(right)) => compare_strings(left, right),
        (JsonValue::Array(left), JsonValue::Array(right)) => compare_sequences(left, right),
        (JsonValue::Object(left), JsonValue::Object(right)) => compare_objects(left, right),
        _ => Ordering::Equal,
    }
}

/// Compares two JSON number texts numerically.
fn compare_numbers(left: &str, right: &str) -> Ordering {
    match (Decimal::parse(left), Decimal::parse(right)) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

/// Compares two JSON arrays element by element.
fn compare_sequences(left: &[JsonValue], right: &[JsonValue]) -> Ordering {
    for (left, right) in left.iter().zip(right) {
        match compare_values(left, right) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    left.len().cmp(&right.len())
}

/// Compares two canonical JSON objects by key, then value.
fn compare_objects(left: &[(String, JsonValue)], right: &[(String, JsonValue)]) -> Ordering {
    for ((left_key, left_value), (right_key, right_value)) in left.iter().zip(right) {
        match compare_strings(left_key, right_key) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
        match compare_values(left_value, right_value) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    left.len().cmp(&right.len())
}

/// Tests jsonb containment recursively.
fn contains_value(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Object(left), JsonValue::Object(right)) => right.iter().all(|(key, value)| {
            left.iter()
                .find(|(left_key, _)| left_key == key)
                .is_some_and(|(_, left_value)| contains_value(left_value, value))
        }),
        (JsonValue::Array(left), JsonValue::Array(right)) => right
            .iter()
            .all(|value| left.iter().any(|item| contains_value(item, value))),
        (JsonValue::Array(left), right) => left.iter().any(|item| contains_value(item, right)),
        (left, right) => compare_values(left, right) == Ordering::Equal,
    }
}

/// Looks up a value by text key.
fn get_path_value<'a>(value: &'a JsonValue, path: &[&str]) -> Option<&'a JsonValue> {
    let mut current = value;
    for segment in path {
        current = match current {
            JsonValue::Object(entries) => entries
                .iter()
                .find(|(key, _)| key == segment)
                .map(|(_, value)| value)?,
            JsonValue::Array(items) => {
                let index: i32 = segment.parse().ok()?;
                let position = resolve_index(i64::from(index), items.len())?;
                items.get(position)?
            }
            _ => return None,
        };
    }
    Some(current)
}

/// Resolves a possibly negative index against `length`.
fn resolve_index(index: i64, length: usize) -> Option<usize> {
    if index >= 0 {
        usize::try_from(index).ok().filter(|index| *index < length)
    } else {
        let from_end = usize::try_from(index.unsigned_abs()).ok()?;
        if from_end == 0 || from_end > length {
            None
        } else {
            Some(length - from_end)
        }
    }
}

/// Returns the text form used by `->>` and `#>>`.
fn value_text(value: &JsonValue) -> Option<String> {
    match value {
        JsonValue::Null => None,
        JsonValue::String(text) => Some(text.clone()),
        other => Some(render_jsonb_string(other)),
    }
}

/// Renders a JSON value with PostgreSQL's `jsonb` output spacing.
fn render_jsonb_string(value: &JsonValue) -> String {
    struct Rendered<'a>(&'a JsonValue);
    impl fmt::Display for Rendered<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            render_jsonb(self.0, f)
        }
    }
    Rendered(value).to_string()
}

/// Deletes the value at `path`, returning the modified value.
fn delete_path_value(value: JsonValue, path: &[&str]) -> JsonValue {
    let Some((first, rest)) = path.split_first() else {
        return value;
    };
    match value {
        JsonValue::Object(mut entries) => {
            if rest.is_empty() {
                entries.retain(|(key, _)| key != first);
            } else if let Some(position) = entries.iter().position(|(key, _)| key == first) {
                let (key, value) = entries.remove(position);
                entries.insert(position, (key, delete_path_value(value, rest)));
            }
            JsonValue::Object(entries)
        }
        JsonValue::Array(mut items) => {
            if let Ok(index) = first.parse::<i64>() {
                if let Some(position) = resolve_index(index, items.len()) {
                    if rest.is_empty() {
                        items.remove(position);
                    } else {
                        let value = items.remove(position);
                        items.insert(position, delete_path_value(value, rest));
                    }
                }
            }
            JsonValue::Array(items)
        }
        other => other,
    }
}

/// Removes JSON null object fields recursively.
fn strip_nulls_value(value: JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(entries) => JsonValue::Object(
            entries
                .into_iter()
                .filter_map(|(key, value)| {
                    if value.is_null() {
                        None
                    } else {
                        Some((key, strip_nulls_value(value)))
                    }
                })
                .collect(),
        ),
        JsonValue::Array(items) => {
            JsonValue::Array(items.into_iter().map(strip_nulls_value).collect())
        }
        other => other,
    }
}

/// A normalized decimal number: `(-1)^negative * digits * 10^exponent`.
///
/// `digits` has no leading or trailing zeros and is `"0"` for zero.
#[derive(Clone, Debug)]
struct Decimal {
    negative: bool,
    digits: String,
    exponent: i64,
}

impl Decimal {
    /// Parses a JSON number and normalizes its representation.
    fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let mut index = 0;
        let mut negative = false;
        if bytes.get(index) == Some(&b'-') {
            negative = true;
            index += 1;
        }
        let integer_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == integer_start {
            return None;
        }
        let mut digits = String::from(&text[integer_start..index]);
        let mut fraction_length = 0i64;
        if bytes.get(index) == Some(&b'.') {
            index += 1;
            let fraction_start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == fraction_start {
                return None;
            }
            fraction_length = i64::try_from(index - fraction_start).ok()?;
            digits.push_str(&text[fraction_start..index]);
        }
        let mut exponent = 0i64;
        if matches!(bytes.get(index), Some(b'e' | b'E')) {
            index += 1;
            let mut exponent_negative = false;
            if matches!(bytes.get(index), Some(b'+' | b'-')) {
                exponent_negative = bytes[index] == b'-';
                index += 1;
            }
            let exponent_start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == exponent_start {
                return None;
            }
            let magnitude: i64 = text[exponent_start..index].parse().ok()?;
            exponent = if exponent_negative {
                -magnitude
            } else {
                magnitude
            };
        }
        if index != bytes.len() {
            return None;
        }

        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Some(Self {
                negative: false,
                digits: "0".to_owned(),
                exponent: 0,
            });
        }
        digits = trimmed.to_owned();
        let mut exponent = exponent.checked_sub(fraction_length)?;
        while digits.ends_with('0') {
            digits.pop();
            exponent = exponent.checked_add(1)?;
        }
        Some(Self {
            negative,
            digits,
            exponent,
        })
    }

    /// Returns the canonical text form.
    fn to_text(&self) -> String {
        if self.digits == "0" {
            return "0".to_owned();
        }
        let mut text = String::new();
        if self.negative {
            text.push('-');
        }
        let length = self.digits.len() as i128;
        let exponent = i128::from(self.exponent);
        let point = length + exponent;
        if (0..=1000).contains(&exponent) {
            text.push_str(&self.digits);
            for _ in 0..exponent {
                text.push('0');
            }
        } else if exponent < 0 && point > 0 && -exponent <= 1000 {
            let point = point as usize;
            text.push_str(&self.digits[..point]);
            text.push('.');
            text.push_str(&self.digits[point..]);
        } else if exponent < 0 && point <= 0 && -point <= 1000 {
            text.push_str("0.");
            for _ in 0..-point {
                text.push('0');
            }
            text.push_str(&self.digits);
        } else {
            text.push_str(&self.digits[..1]);
            if self.digits.len() > 1 {
                text.push('.');
                text.push_str(&self.digits[1..]);
            }
            text.push('e');
            text.push_str(&(point - 1).to_string());
        }
        text
    }

    /// Returns whether this is zero.
    fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    /// Compares the magnitudes, ignoring signs.
    fn cmp_magnitude(&self, other: &Self) -> Ordering {
        let left_order = self.digits.len() as i128 + i128::from(self.exponent);
        let right_order = other.digits.len() as i128 + i128::from(other.exponent);
        match left_order.cmp(&right_order) {
            Ordering::Equal => {
                let left = self.digits.as_bytes();
                let right = other.digits.as_bytes();
                let length = left.len().max(right.len());
                let left_padding = std::iter::repeat_n(b'0', length - left.len());
                let right_padding = std::iter::repeat_n(b'0', length - right.len());
                for (left, right) in left
                    .iter()
                    .copied()
                    .chain(left_padding)
                    .zip(right.iter().copied().chain(right_padding))
                {
                    match left.cmp(&right) {
                        Ordering::Equal => {}
                        ordering => return ordering,
                    }
                }
                Ordering::Equal
            }
            ordering => ordering,
        }
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.is_zero() || other.is_zero() {
            return match (self.is_zero(), other.is_zero()) {
                (true, true) => Ordering::Equal,
                (true, false) => {
                    if other.negative {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
                (false, true) => {
                    if self.negative {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
                (false, false) => Ordering::Equal,
            };
        }
        if self.negative != other.negative {
            return if self.negative {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let magnitude = self.cmp_magnitude(other);
        if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}
