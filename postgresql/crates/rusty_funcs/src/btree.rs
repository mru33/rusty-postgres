//! PostgreSQL B-tree comparison and equal-image support functions.

use std::cmp::Ordering;

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_CHAR, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERNAL, OID_NAME, OID_OID, OID_OIDVECTOR, OID_TEXT, OID_TID, OID_VOID,
};

use crate::compare::{cmp, compare_values};
use crate::error::FuncError;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers the B-tree comparison and equal-image support functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "btarraycmp",
        &[OID_ANY, OID_ANY],
        OID_INT4,
        true,
        btarraycmp,
    )?;
    scalar(
        registry,
        "btboolcmp",
        &[OID_BOOL, OID_BOOL],
        OID_INT4,
        true,
        btboolcmp,
    )?;
    scalar(
        registry,
        "btbpchar_pattern_cmp",
        &[OID_BPCHAR, OID_BPCHAR],
        OID_INT4,
        true,
        btbpchar_pattern_cmp,
    )?;
    scalar(
        registry,
        "btcharcmp",
        &[OID_CHAR, OID_CHAR],
        OID_INT4,
        true,
        btcharcmp,
    )?;
    for (name, args) in [
        ("btint2cmp", &[OID_INT2, OID_INT2][..]),
        ("btint4cmp", &[OID_INT4, OID_INT4]),
        ("btint8cmp", &[OID_INT8, OID_INT8]),
        ("btint24cmp", &[OID_INT2, OID_INT4]),
        ("btint42cmp", &[OID_INT4, OID_INT2]),
        ("btint28cmp", &[OID_INT2, OID_INT8]),
        ("btint82cmp", &[OID_INT8, OID_INT2]),
        ("btint48cmp", &[OID_INT4, OID_INT8]),
        ("btint84cmp", &[OID_INT8, OID_INT4]),
        ("btfloat4cmp", &[OID_FLOAT4, OID_FLOAT4]),
        ("btfloat8cmp", &[OID_FLOAT8, OID_FLOAT8]),
        ("btfloat48cmp", &[OID_FLOAT4, OID_FLOAT8]),
        ("btfloat84cmp", &[OID_FLOAT8, OID_FLOAT4]),
        ("btoidcmp", &[OID_OID, OID_OID]),
        ("btnamecmp", &[OID_NAME, OID_NAME]),
        ("bttextcmp", &[OID_TEXT, OID_TEXT]),
        ("btnametextcmp", &[OID_NAME, OID_TEXT]),
        ("bttextnamecmp", &[OID_TEXT, OID_NAME]),
        ("bttidcmp", &[OID_TID, OID_TID]),
    ] {
        scalar(registry, name, args, OID_INT4, true, cmp)?;
    }
    scalar(
        registry,
        "btoidvectorcmp",
        &[OID_OIDVECTOR, OID_OIDVECTOR],
        OID_INT4,
        true,
        btoidvectorcmp,
    )?;
    scalar(
        registry,
        "btequalimage",
        &[OID_OID],
        OID_BOOL,
        true,
        btequalimage,
    )?;
    scalar(
        registry,
        "btvarstrequalimage",
        &[OID_OID],
        OID_BOOL,
        true,
        btvarstrequalimage,
    )?;

    for &name in BT_SUPPORT_FUNCS {
        scalar(registry, name, &[OID_INTERNAL], OID_VOID, false, bt_support_stub)?;
    }
    Ok(())
}

/// Encodes an ordering as PostgreSQL's `int4` comparison result.
const fn ordering_code(ordering: Ordering) -> i32 {
    match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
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

/// `btoidvectorcmp(oidvector, oidvector)`.
///
/// Compares oidvectors first by length and then element by element, like
/// PostgreSQL's `btoidvectorcmp`.
fn btoidvectorcmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = match args.first() {
        Some(Datum::OidVector(value)) => value,
        other => return Err(wrong_type("oidvector", other)),
    };
    let right = match args.get(1) {
        Some(Datum::OidVector(value)) => value,
        other => return Err(wrong_type("oidvector", other)),
    };
    let ordering = left
        .0
        .len()
        .cmp(&right.0.len())
        .then_with(|| left.0.cmp(&right.0));
    Ok(Datum::Int4(ordering_code(ordering)))
}

/// Extracts a `bpchar` argument with PostgreSQL's trailing-space trimming.
fn bpchar_text<'a>(args: &'a [Datum], index: usize) -> Result<&'a str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.trim_end_matches(' ')),
        other => Err(wrong_type("character", other)),
    }
}

/// Extracts the single byte stored in a `"char"` argument.
fn char_byte(args: &[Datum], index: usize) -> Result<u8, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.bytes().next().unwrap_or(0)),
        other => Err(wrong_type("\"char\"", other)),
    }
}

/// `btarraycmp(anyarray, anyarray)`.
///
/// Compares arrays lexicographically with NULL elements sorting after
/// non-NULL elements, then by element count.
fn btarraycmp(args: &[Datum]) -> Result<Datum, FuncError> {
    match (args.first(), args.get(1)) {
        (Some(Datum::Array(_)), Some(Datum::Array(_))) => {
            let ordering = compare_values(&args[0], &args[1])?;
            Ok(Datum::Int4(ordering_code(ordering)))
        }
        (Some(Datum::Array(_)), Some(other)) => Err(wrong_type("anyarray", Some(other))),
        (other, _) => Err(wrong_type("anyarray", other)),
    }
}

/// `btboolcmp(boolean, boolean)`.
fn btboolcmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = match args.first() {
        Some(Datum::Bool(value)) => *value,
        other => return Err(wrong_type("boolean", other)),
    };
    let right = match args.get(1) {
        Some(Datum::Bool(value)) => *value,
        other => return Err(wrong_type("boolean", other)),
    };
    Ok(Datum::Int4(ordering_code(left.cmp(&right))))
}

/// `btbpchar_pattern_cmp(bpchar, bpchar)`.
///
/// Compares trailing-space-trimmed values bytewise, like PostgreSQL's
/// `internal_bpchar_pattern_compare`.
fn btbpchar_pattern_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bpchar_text(args, 0)?;
    let right = bpchar_text(args, 1)?;
    Ok(Datum::Int4(ordering_code(
        left.as_bytes().cmp(right.as_bytes()),
    )))
}

/// `btcharcmp("char", "char")`.
///
/// Compares single bytes as unsigned values, matching PostgreSQL's
/// `btcharcmp`.
fn btcharcmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = char_byte(args, 0)?;
    let right = char_byte(args, 1)?;
    Ok(Datum::Int4(ordering_code(left.cmp(&right))))
}

/// `btequalimage(oid)`: whether an operator class supports equal-image
/// optimizations.
///
/// PostgreSQL's `btequalimage` returns `true` unconditionally.
fn btequalimage(args: &[Datum]) -> Result<Datum, FuncError> {
    oid_arg(args, 0)?;
    Ok(Datum::Bool(true))
}

/// `btvarstrequalimage(oid)`: whether a character operator class supports
/// equal-image optimizations for its collation.
///
/// PostgreSQL returns `true` for deterministic collations. This server only
/// implements deterministic collations, so the result is always `true`.
fn btvarstrequalimage(args: &[Datum]) -> Result<Datum, FuncError> {
    oid_arg(args, 0)?;
    Ok(Datum::Bool(true))
}

/// B-tree sortsupport/skipsupport helper function names from PostgreSQL 18.
///
/// These take `(internal)` and return `void`. This project does not implement
/// the full sort/skip support protocol, but registers the names so catalog
/// lookups and direct calls do not fail.
const BT_SUPPORT_FUNCS: &[&str] = &[
    "bpchar_sortsupport",
    "btboolskipsupport",
    "btbpchar_pattern_sortsupport",
    "btcharskipsupport",
    "btfloat4sortsupport",
    "btfloat8sortsupport",
    "btint2skipsupport",
    "btint2sortsupport",
    "btint4skipsupport",
    "btint4sortsupport",
    "btint8skipsupport",
    "btint8sortsupport",
    "btnamesortsupport",
    "btoidskipsupport",
    "btoidsortsupport",
    "bttext_pattern_sortsupport",
    "bttextsortsupport",
];

fn bt_support_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// Extracts an `oid` argument.
fn oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        other => Err(wrong_type("oid", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::Implementation;

    #[test]
    fn btree_support_functions_registered() {
        let registry = Registry::bootstrap();
        for &name in BT_SUPPORT_FUNCS {
            let def = registry
                .lookup(name, &[OID_INTERNAL])
                .unwrap_or_else(|e| panic!("{name} not found: {e}"));
            assert_eq!(def.ret, OID_VOID, "{name} ret");
            let out = match &def.implementation {
                Implementation::Scalar(f) => f(&[Datum::Null]).unwrap(),
                _ => panic!("{name} not scalar"),
            };
            assert_eq!(out, Datum::Null, "{name} should return null/void");
        }
    }
}
