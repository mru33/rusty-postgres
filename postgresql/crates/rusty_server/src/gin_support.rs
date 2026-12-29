//! GIN key extraction and query construction for SQL values.
//!
//! The index stores tagged keys derived from each indexed SQL value. Every
//! non-NULL value also stores a presence marker so containment/equality
//! predicates with an empty right-hand document can still be served by the
//! index. Queries build the matching key set; the executor always rechecks the
//! exact SQL predicate, so a key query only needs to be a superset of the true
//! matches.

use std::collections::BTreeSet;

use rusty_exec::GinOperator;
use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::oid::{OID_BPCHAR, OID_JSONB, OID_NAME, OID_TEXT, OID_VARCHAR};
use rusty_types::typeio::array_element_oid;

use rusty_index::GinQuery;

const TAG_ELEMENT: u8 = 0;
const TAG_TEXT: u8 = 1;
const TAG_JSON_STRING: u8 = 2;
const TAG_JSON_SCALAR: u8 = 3;
const TAG_EMPTY: u8 = 4;
const TAG_PRESENT: u8 = 5;

/// The operator-class domain of one GIN-indexed column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GinColumnKind {
    Array,
    Jsonb,
    Text,
}

/// Maps a SQL type OID to the default GIN operator class domain.
pub(crate) fn gin_kind_for_type(type_oid: u32) -> Option<GinColumnKind> {
    if type_oid == OID_JSONB {
        Some(GinColumnKind::Jsonb)
    } else if matches!(type_oid, OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME) {
        Some(GinColumnKind::Text)
    } else if array_element_oid(type_oid).is_some() {
        Some(GinColumnKind::Array)
    } else {
        None
    }
}

/// Builds one tagged index key for `column`.
fn make_key(column: usize, tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(3 + payload.len());
    key.extend_from_slice(&(column as u16).to_le_bytes());
    key.push(tag);
    key.extend_from_slice(payload);
    key
}

fn present_key(column: usize) -> Vec<u8> {
    make_key(column, TAG_PRESENT, &[])
}

fn empty_key(column: usize) -> Vec<u8> {
    make_key(column, TAG_EMPTY, &[])
}

fn text_key(column: usize, text: &str) -> Vec<u8> {
    make_key(column, TAG_TEXT, text.as_bytes())
}

fn json_string_key(column: usize, text: &str) -> Vec<u8> {
    make_key(column, TAG_JSON_STRING, text.as_bytes())
}

/// Encodes one datum as a self-describing byte string used inside array
/// element keys.
fn encode_datum(value: &Datum) -> Vec<u8> {
    let mut bytes = Vec::new();
    match value {
        Datum::Null => {
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
        other => {
            let text = other.to_string();
            bytes.extend_from_slice(&other.type_oid().to_le_bytes());
            bytes.extend_from_slice(&(text.len() as u32).to_le_bytes());
            bytes.extend_from_slice(text.as_bytes());
        }
    }
    bytes
}

fn array_element_keys(column: usize, value: &Datum) -> Option<Vec<Vec<u8>>> {
    let Datum::Array(items) = value else {
        return None;
    };
    let mut keys = BTreeSet::new();
    for item in items {
        keys.insert(make_key(column, TAG_ELEMENT, &encode_datum(item)));
    }
    Some(keys.into_iter().collect())
}

fn collect_json_tokens(column: usize, value: &JsonValue, tokens: &mut BTreeSet<Vec<u8>>) {
    match value {
        JsonValue::Object(entries) => {
            for (key, item) in entries {
                tokens.insert(json_string_key(column, key));
                collect_json_tokens(column, item, tokens);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                collect_json_tokens(column, item, tokens);
            }
        }
        JsonValue::String(text) => {
            tokens.insert(json_string_key(column, text));
        }
        other => {
            tokens.insert(make_key(
                column,
                TAG_JSON_SCALAR,
                other.to_string().as_bytes(),
            ));
        }
    }
}

fn json_keys(column: usize, value: &Datum) -> Option<Vec<Vec<u8>>> {
    let text = match value {
        Datum::Jsonb(text) | Datum::Json(text) | Datum::Text(text) => text,
        _ => return None,
    };
    let jsonb = Jsonb::parse(text).ok()?;
    let mut tokens = BTreeSet::new();
    collect_json_tokens(column, jsonb.as_value(), &mut tokens);
    Some(tokens.into_iter().collect())
}

fn text_array_values(value: &Datum) -> Option<Vec<String>> {
    match value {
        Datum::Array(items) => items
            .iter()
            .map(|item| match item {
                Datum::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        Datum::Text(text) => rusty_types::jsonb::parse_path(text).ok(),
        _ => None,
    }
}

/// Extracts the GIN keys stored for one indexed value of `column`.
pub(crate) fn index_keys(kind: GinColumnKind, column: usize, value: &Datum) -> Vec<Vec<u8>> {
    if value.is_null() {
        return Vec::new();
    }
    let mut keys = vec![present_key(column)];
    match kind {
        GinColumnKind::Array => {
            let elements = match value {
                Datum::Array(items) => items,
                _ => return keys,
            };
            if elements.is_empty() {
                keys.push(empty_key(column));
            } else if let Some(element_keys) = array_element_keys(column, value) {
                keys.extend(element_keys);
            }
        }
        GinColumnKind::Jsonb => match json_keys(column, value) {
            Some(tokens) if tokens.is_empty() => keys.push(empty_key(column)),
            Some(tokens) => keys.extend(tokens),
            None => {}
        },
        GinColumnKind::Text => {
            let text = match value {
                Datum::Text(text) => text.clone(),
                other => other.to_string(),
            };
            keys.push(text_key(column, &text));
        }
    }
    keys
}

/// Builds the key query for `column = value`.
pub(crate) fn equality_query(
    kind: GinColumnKind,
    column: usize,
    value: &Datum,
) -> Option<GinQuery> {
    if value.is_null() {
        return Some(GinQuery::Exists(Vec::new()));
    }
    match kind {
        GinColumnKind::Array => {
            let keys = array_element_keys(column, value)?;
            if keys.is_empty() {
                Some(GinQuery::Exists(present_key(column)))
            } else {
                Some(GinQuery::Contains(keys))
            }
        }
        GinColumnKind::Jsonb => match json_keys(column, value) {
            Some(keys) if keys.is_empty() => Some(GinQuery::Exists(present_key(column))),
            Some(keys) => Some(GinQuery::Contains(keys)),
            None => None,
        },
        GinColumnKind::Text => {
            let text = match value {
                Datum::Text(text) => text.clone(),
                other => other.to_string(),
            };
            Some(GinQuery::Exists(text_key(column, &text)))
        }
    }
}

/// Builds the key query for one GIN operator.
pub(crate) fn condition_query(
    kind: GinColumnKind,
    column: usize,
    operator: GinOperator,
    value: &Datum,
) -> Option<GinQuery> {
    if value.is_null() {
        return Some(GinQuery::Exists(Vec::new()));
    }
    match operator {
        GinOperator::Contains => equality_query(kind, column, value),
        GinOperator::ContainedBy => match kind {
            GinColumnKind::Array => {
                let mut keys = array_element_keys(column, value)?;
                keys.push(empty_key(column));
                Some(GinQuery::Overlaps(keys))
            }
            GinColumnKind::Jsonb => {
                let mut keys = json_keys(column, value)?;
                keys.push(empty_key(column));
                Some(GinQuery::Overlaps(keys))
            }
            GinColumnKind::Text => None,
        },
        GinOperator::Overlaps => match kind {
            GinColumnKind::Array => {
                let keys = array_element_keys(column, value)?;
                Some(GinQuery::Overlaps(keys))
            }
            GinColumnKind::Jsonb | GinColumnKind::Text => None,
        },
        GinOperator::Exists => match kind {
            GinColumnKind::Jsonb => match value {
                Datum::Text(text) => Some(GinQuery::Exists(json_string_key(column, text))),
                _ => None,
            },
            GinColumnKind::Array | GinColumnKind::Text => None,
        },
        GinOperator::ExistsAny => match kind {
            GinColumnKind::Jsonb => {
                let values = text_array_values(value)?;
                Some(GinQuery::ExistsAny(
                    values
                        .iter()
                        .map(|text| json_string_key(column, text))
                        .collect(),
                ))
            }
            GinColumnKind::Array | GinColumnKind::Text => None,
        },
        GinOperator::ExistsAll => match kind {
            GinColumnKind::Jsonb => {
                let values = text_array_values(value)?;
                if values.is_empty() {
                    Some(GinQuery::Exists(present_key(column)))
                } else {
                    Some(GinQuery::ExistsAll(
                        values
                            .iter()
                            .map(|text| json_string_key(column, text))
                            .collect(),
                    ))
                }
            }
            GinColumnKind::Array | GinColumnKind::Text => None,
        },
    }
}
