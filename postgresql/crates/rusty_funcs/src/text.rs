//! String functions with PostgreSQL's semantics.
//!
//! Text is measured and sliced in characters (Unicode scalar values), not
//! bytes, matching PostgreSQL's behavior in a UTF-8 database. `octet_length`
//! and `starts_with` are the byte-oriented exceptions.

use std::cmp::Ordering;

use rusty_regex::Regex;
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_INT4, OID_INT8, OID_NAME, OID_TEXT,
};

use crate::compare::{cmp, eq, ge, gt, larger, le, lt, ne, register_predicates, smaller};
use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers the built-in text functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let text = &[OID_TEXT];
    let text_text = &[OID_TEXT, OID_TEXT];
    let text_int = &[OID_TEXT, OID_INT4];
    let text_int_text = &[OID_TEXT, OID_INT4, OID_TEXT];
    let text_text_text = &[OID_TEXT, OID_TEXT, OID_TEXT];

    scalar(
        registry,
        "substring",
        &[OID_TEXT, OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        substring,
    )?;
    scalar(
        registry,
        "substring",
        text_int,
        OID_TEXT,
        true,
        substring_from,
    )?;
    scalar(registry, "left", text_int, OID_TEXT, true, left)?;
    scalar(registry, "right", text_int, OID_TEXT, true, right)?;
    scalar(registry, "btrim", text, OID_TEXT, true, btrim)?;
    scalar(registry, "btrim", text_text, OID_TEXT, true, btrim_with)?;
    scalar(registry, "ltrim", text, OID_TEXT, true, ltrim)?;
    scalar(registry, "ltrim", text_text, OID_TEXT, true, ltrim_with)?;
    scalar(registry, "rtrim", text, OID_TEXT, true, rtrim)?;
    scalar(registry, "rtrim", text_text, OID_TEXT, true, rtrim_with)?;
    scalar(registry, "trim", text, OID_TEXT, true, btrim)?;
    scalar(registry, "trim", text_text, OID_TEXT, true, btrim_with)?;
    scalar(registry, "replace", text_text_text, OID_TEXT, true, replace)?;
    scalar(registry, "concat", &[OID_ANY], OID_TEXT, false, concat)?;
    scalar(registry, "||", text_text, OID_TEXT, true, textcat)?;
    scalar(registry, "textcat", text_text, OID_TEXT, true, textcat)?;
    scalar(
        registry,
        "concat_ws",
        &[OID_TEXT, OID_ANY],
        OID_TEXT,
        false,
        concat_ws,
    )?;
    scalar(registry, "position", text_text, OID_INT4, true, position)?;
    scalar(registry, "strpos", text_text, OID_INT4, true, strpos)?;
    scalar(
        registry,
        "split_part",
        &[OID_TEXT, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        split_part,
    )?;
    scalar(registry, "repeat", text_int, OID_TEXT, true, repeat)?;
    scalar(registry, "reverse", text, OID_TEXT, true, reverse)?;
    scalar(registry, "lpad", text_int, OID_TEXT, true, lpad)?;
    scalar(registry, "lpad", text_int_text, OID_TEXT, true, lpad_with)?;
    scalar(registry, "rpad", text_int, OID_TEXT, true, rpad)?;
    scalar(registry, "rpad", text_int_text, OID_TEXT, true, rpad_with)?;
    for name in ["starts_with", "^@"] {
        scalar(registry, name, text_text, OID_BOOL, true, starts_with)?;
    }
    for (name, function) in [
        (
            "text_pattern_lt",
            text_pattern_lt as crate::function::ScalarFn,
        ),
        ("~<~", text_pattern_lt),
        ("text_pattern_le", text_pattern_le),
        ("~<=~", text_pattern_le),
        ("text_pattern_ge", text_pattern_ge),
        ("~>=~", text_pattern_ge),
        ("text_pattern_gt", text_pattern_gt),
        ("~>~", text_pattern_gt),
    ] {
        scalar(registry, name, text_text, OID_BOOL, true, function)?;
    }
    scalar(
        registry,
        "bttext_pattern_cmp",
        text_text,
        OID_INT4,
        true,
        bttext_pattern_cmp,
    )?;
    let bpchar_pair: &'static [u32] = &[OID_BPCHAR, OID_BPCHAR];
    for (name, function) in [
        (
            "bpchar_pattern_lt",
            bpchar_pattern_lt as crate::function::ScalarFn,
        ),
        ("bpchar_pattern_le", bpchar_pattern_le),
        ("bpchar_pattern_ge", bpchar_pattern_ge),
        ("bpchar_pattern_gt", bpchar_pattern_gt),
    ] {
        scalar(registry, name, bpchar_pair, OID_BOOL, true, function)?;
    }
    scalar(registry, "chr", &[OID_INT4], OID_TEXT, true, chr)?;
    scalar(registry, "ascii", text, OID_INT4, true, ascii)?;
    scalar(registry, "quote_ident", text, OID_TEXT, true, quote_ident)?;
    scalar(
        registry,
        "quote_literal",
        text,
        OID_TEXT,
        true,
        quote_literal,
    )?;
    scalar(
        registry,
        "quote_nullable",
        text,
        OID_TEXT,
        false,
        quote_nullable,
    )?;
    scalar(
        registry,
        "substr",
        &[OID_TEXT, OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        substring,
    )?;
    scalar(registry, "substr", text_int, OID_TEXT, true, substring_from)?;
    scalar(
        registry,
        "substring",
        text_text_text,
        OID_TEXT,
        true,
        substring_similar,
    )?;
    scalar(
        registry,
        "overlay",
        &[OID_TEXT, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        overlay,
    )?;
    scalar(
        registry,
        "overlay",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        overlay_with_length,
    )?;
    scalar(
        registry,
        "translate",
        text_text_text,
        OID_TEXT,
        true,
        translate,
    )?;
    scalar(
        registry,
        "parse_ident",
        text,
        OID_TEXT_ARRAY,
        true,
        parse_ident,
    )?;
    scalar(
        registry,
        "parse_ident",
        &[OID_TEXT, OID_BOOL],
        OID_TEXT_ARRAY,
        true,
        parse_ident_strict,
    )?;
    scalar(registry, "unistr", text, OID_TEXT, true, unistr)?;
    scalar(registry, "to_hex", &[OID_INT4], OID_TEXT, true, to_hex_int4)?;
    scalar(registry, "to_hex", &[OID_INT8], OID_TEXT, true, to_hex_int8)?;
    scalar(registry, "to_bin", &[OID_INT4], OID_TEXT, true, to_bin_int4)?;
    scalar(registry, "to_bin", &[OID_INT8], OID_TEXT, true, to_bin_int8)?;
    scalar(registry, "to_oct", &[OID_INT4], OID_TEXT, true, to_oct_int4)?;
    scalar(registry, "to_oct", &[OID_INT8], OID_TEXT, true, to_oct_int8)?;
    register_text_comparisons(registry)?;
    Ok(())
}

/// Registers the comparison, ordering and concatenation functions for the
/// text, bpchar, name, char and bytea families.
fn register_text_comparisons(registry: &mut Registry) -> Result<(), FuncError> {
    let text_pair: &'static [u32] = &[OID_TEXT, OID_TEXT];
    register_predicates(
        registry,
        text_pair,
        &[
            ("texteq", eq),
            ("textne", ne),
            ("text_lt", lt),
            ("text_le", le),
            ("text_gt", gt),
            ("text_ge", ge),
        ],
    )?;
    scalar(registry, "text_larger", text_pair, OID_TEXT, true, larger)?;
    scalar(registry, "text_smaller", text_pair, OID_TEXT, true, smaller)?;

    let bpchar_pair: &'static [u32] = &[OID_BPCHAR, OID_BPCHAR];
    register_predicates(
        registry,
        bpchar_pair,
        &[
            ("bpchareq", bpchar_eq),
            ("bpcharne", bpchar_ne),
            ("bpcharlt", bpchar_lt),
            ("bpcharle", bpchar_le),
            ("bpchargt", bpchar_gt),
            ("bpcharge", bpchar_ge),
        ],
    )?;
    scalar(
        registry,
        "bpcharcmp",
        bpchar_pair,
        OID_INT4,
        true,
        bpchar_cmp,
    )?;
    scalar(
        registry,
        "bpchar_larger",
        bpchar_pair,
        OID_BPCHAR,
        true,
        bpchar_larger,
    )?;
    scalar(
        registry,
        "bpchar_smaller",
        bpchar_pair,
        OID_BPCHAR,
        true,
        bpchar_smaller,
    )?;

    let name_pair: &'static [u32] = &[OID_NAME, OID_NAME];
    register_predicates(
        registry,
        name_pair,
        &[
            ("nameeq", eq),
            ("namene", ne),
            ("namelt", lt),
            ("namele", le),
            ("namegt", gt),
            ("namege", ge),
        ],
    )?;
    register_predicates(
        registry,
        &[OID_NAME, OID_TEXT],
        &[
            ("nameeqtext", eq),
            ("namenetext", ne),
            ("namelttext", lt),
            ("nameletext", le),
            ("namegttext", gt),
            ("namegetext", ge),
        ],
    )?;
    register_predicates(
        registry,
        &[OID_TEXT, OID_NAME],
        &[
            ("texteqname", eq),
            ("textnename", ne),
            ("textltname", lt),
            ("textlename", le),
            ("textgtname", gt),
            ("textgename", ge),
        ],
    )?;

    let char_pair: &'static [u32] = &[OID_CHAR, OID_CHAR];
    register_predicates(
        registry,
        char_pair,
        &[
            ("chareq", eq),
            ("charne", ne),
            ("charlt", lt),
            ("charle", le),
            ("chargt", gt),
            ("charge", ge),
        ],
    )?;

    let bytea_pair: &'static [u32] = &[OID_BYTEA, OID_BYTEA];
    register_predicates(
        registry,
        bytea_pair,
        &[
            ("byteaeq", eq),
            ("byteane", ne),
            ("bytealt", lt),
            ("byteale", le),
            ("byteagt", gt),
            ("byteage", ge),
        ],
    )?;
    scalar(registry, "byteacmp", bytea_pair, OID_INT4, true, cmp)?;
    scalar(
        registry,
        "bytea_larger",
        bytea_pair,
        OID_BYTEA,
        true,
        larger,
    )?;
    scalar(
        registry,
        "bytea_smaller",
        bytea_pair,
        OID_BYTEA,
        true,
        smaller,
    )?;
    scalar(registry, "byteacat", bytea_pair, OID_BYTEA, true, bytea_cat)?;

    scalar(
        registry,
        "anytextcat",
        &[OID_ANY, OID_TEXT],
        OID_TEXT,
        true,
        anytextcat,
    )?;
    scalar(
        registry,
        "anytextcat",
        &[OID_TEXT, OID_ANY],
        OID_TEXT,
        true,
        textanycat,
    )?;
    scalar(
        registry,
        "textanycat",
        &[OID_TEXT, OID_ANY],
        OID_TEXT,
        true,
        textanycat,
    )?;
    scalar(
        registry,
        "textanycat",
        &[OID_ANY, OID_TEXT],
        OID_TEXT,
        true,
        anytextcat,
    )?;
    Ok(())
}

/// Extracts a `bpchar` argument, ignoring trailing spaces as PostgreSQL's
/// `bpchar` comparisons do.
fn bpchar_text(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.trim_end_matches(' ')),
        other => Err(wrong_type("character", other)),
    }
}

/// Macro for the `bpchar` comparison predicates.
macro_rules! bpchar_compare {
    ($name:ident, $predicate:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let ordering = bpchar_text(args, 0)?.cmp(bpchar_text(args, 1)?);
            let predicate: fn(Ordering) -> bool = $predicate;
            Ok(Datum::Bool(predicate(ordering)))
        }
    };
}

bpchar_compare!(bpchar_eq, Ordering::is_eq);
bpchar_compare!(bpchar_ne, Ordering::is_ne);
bpchar_compare!(bpchar_lt, Ordering::is_lt);
bpchar_compare!(bpchar_le, Ordering::is_le);
bpchar_compare!(bpchar_gt, Ordering::is_gt);
bpchar_compare!(bpchar_ge, Ordering::is_ge);

/// `bpcharcmp(bpchar, bpchar)`, ignoring trailing spaces.
fn bpchar_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(ordering_to_int(
        bpchar_text(args, 0)?.cmp(bpchar_text(args, 1)?),
    ))
}

/// `bpchar_larger(bpchar, bpchar)`.
fn bpchar_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bpchar_text(args, 0)?;
    let right = bpchar_text(args, 1)?;
    let index = if left >= right { 0 } else { 1 };
    Ok(args
        .get(index)
        .cloned()
        .ok_or_else(|| wrong_type("character", None))?)
}

/// `bpchar_smaller(bpchar, bpchar)`.
fn bpchar_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bpchar_text(args, 0)?;
    let right = bpchar_text(args, 1)?;
    let index = if left <= right { 0 } else { 1 };
    Ok(args
        .get(index)
        .cloned()
        .ok_or_else(|| wrong_type("character", None))?)
}

/// Converts an ordering into PostgreSQL's `int4` comparison result.
fn ordering_to_int(ordering: Ordering) -> Datum {
    Datum::Int4(match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    })
}

/// `byteacat(bytea, bytea)`.
fn bytea_cat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = match args.first() {
        Some(Datum::Bytea(value)) => value,
        other => return Err(wrong_type("bytea", other)),
    };
    let right = match args.get(1) {
        Some(Datum::Bytea(value)) => value,
        other => return Err(wrong_type("bytea", other)),
    };
    let mut result = Vec::with_capacity(left.len() + right.len());
    result.extend_from_slice(left);
    result.extend_from_slice(right);
    Ok(Datum::Bytea(result))
}

/// `anytextcat(anynonarray, text)`.
fn anytextcat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = args
        .first()
        .ok_or_else(|| wrong_type("anynonarray", None))?;
    let right = text_arg(args, 1)?;
    Ok(Datum::Text(format!("{left}{right}")))
}

/// `textanycat(text, anynonarray)`.
fn textanycat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = text_arg(args, 0)?;
    let right = args.get(1).ok_or_else(|| wrong_type("anynonarray", None))?;
    Ok(Datum::Text(format!("{left}{right}")))
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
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

/// Converts a character count to the `int4` PostgreSQL returns.
fn char_count(value: usize) -> Result<Datum, FuncError> {
    i32::try_from(value)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `substring(text, start, length)`.
fn substring(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let start = i64::from(int_arg(args, 1)?);
    let length = i64::from(int_arg(args, 2)?);
    if length < 0 {
        return Err(FuncError::Runtime {
            sqlstate: "22011",
            message: "negative substring length not allowed".into(),
        });
    }
    let (start, length) = if start < 1 {
        (1, length + start - 1)
    } else {
        (start, length)
    };
    if length <= 0 {
        return Ok(Datum::Text(String::new()));
    }
    let skip = usize::try_from(start - 1).unwrap_or(usize::MAX);
    let take = usize::try_from(length).unwrap_or(usize::MAX);
    Ok(Datum::Text(
        text.chars().skip(skip).take(take).collect::<String>(),
    ))
}

/// `substring(text, start)`, returning everything from `start` on.
fn substring_from(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let start = i64::from(int_arg(args, 1)?);
    if start <= 1 {
        return Ok(Datum::Text(text.to_owned()));
    }
    let skip = usize::try_from(start - 1).unwrap_or(usize::MAX);
    Ok(Datum::Text(text.chars().skip(skip).collect()))
}

/// `left(text, n)`.
fn left(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let count = i64::from(int_arg(args, 1)?);
    let chars: Vec<char> = text.chars().collect();
    let length = chars.len();
    let take = if count < 0 {
        (length as i64 + count).max(0) as usize
    } else {
        (count as usize).min(length)
    };
    Ok(Datum::Text(chars[..take].iter().collect()))
}

/// `right(text, n)`.
fn right(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let count = i64::from(int_arg(args, 1)?);
    let chars: Vec<char> = text.chars().collect();
    let length = chars.len();
    let skip = if count < 0 {
        (-count).min(length as i64) as usize
    } else {
        length.saturating_sub(count as usize)
    };
    Ok(Datum::Text(chars[skip..].iter().collect()))
}

/// `btrim(text)`.
fn btrim(args: &[Datum]) -> Result<Datum, FuncError> {
    btrim_with_chars(args, ' ')
}

/// `btrim(text, characters)`.
fn btrim_with(args: &[Datum]) -> Result<Datum, FuncError> {
    let characters: Vec<char> = text_arg(args, 1)?.chars().collect();
    trim_chars(
        args,
        |character| characters.contains(&character),
        true,
        true,
    )
}

/// `ltrim(text)`.
fn ltrim(args: &[Datum]) -> Result<Datum, FuncError> {
    ltrim_with_chars(args, ' ')
}

/// `ltrim(text, characters)`.
fn ltrim_with(args: &[Datum]) -> Result<Datum, FuncError> {
    let characters: Vec<char> = text_arg(args, 1)?.chars().collect();
    trim_chars(
        args,
        |character| characters.contains(&character),
        true,
        false,
    )
}

/// `rtrim(text)`.
fn rtrim(args: &[Datum]) -> Result<Datum, FuncError> {
    rtrim_with_chars(args, ' ')
}

/// `rtrim(text, characters)`.
fn rtrim_with(args: &[Datum]) -> Result<Datum, FuncError> {
    let characters: Vec<char> = text_arg(args, 1)?.chars().collect();
    trim_chars(
        args,
        |character| characters.contains(&character),
        false,
        true,
    )
}

/// Trims a single character from both ends.
fn btrim_with_chars(args: &[Datum], trim: char) -> Result<Datum, FuncError> {
    trim_chars(args, |character| character == trim, true, true)
}

/// Trims a single character from the left.
fn ltrim_with_chars(args: &[Datum], trim: char) -> Result<Datum, FuncError> {
    trim_chars(args, |character| character == trim, true, false)
}

/// Trims a single character from the right.
fn rtrim_with_chars(args: &[Datum], trim: char) -> Result<Datum, FuncError> {
    trim_chars(args, |character| character == trim, false, true)
}

/// Trims characters selected by `trim` from the requested ends.
fn trim_chars(
    args: &[Datum],
    trim: impl Fn(char) -> bool,
    from_left: bool,
    from_right: bool,
) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let mut start = 0;
    let mut end = text.len();
    if from_left {
        start = text
            .char_indices()
            .find(|(_, character)| !trim(*character))
            .map_or(end, |(offset, _)| offset);
    }
    if from_right {
        end = text
            .char_indices()
            .rev()
            .find(|(_, character)| !trim(*character))
            .map_or(start, |(offset, character)| offset + character.len_utf8());
    }
    Ok(Datum::Text(text[start..end.max(start)].to_owned()))
}

/// `replace(text, from, to)`.
fn replace(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let from = text_arg(args, 1)?;
    let to = text_arg(args, 2)?;
    if from.is_empty() {
        return Ok(Datum::Text(text.to_owned()));
    }
    Ok(Datum::Text(text.replace(from, to)))
}

/// `text || text` and `textcat(text, text)`.
fn textcat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = text_arg(args, 0)?;
    let right = text_arg(args, 1)?;
    let mut out = String::with_capacity(left.len() + right.len());
    out.push_str(left);
    out.push_str(right);
    Ok(Datum::Text(out))
}

/// `concat(any, ...)`, ignoring `NULL` arguments.
fn concat(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut result = String::new();
    for value in args {
        if !value.is_null() {
            result.push_str(&value.to_string());
        }
    }
    Ok(Datum::Text(result))
}

/// `concat_ws(separator, any, ...)`, skipping `NULL` values.
///
/// A `NULL` separator makes the whole result `NULL`. Array arguments are
/// flattened into their elements.
fn concat_ws(args: &[Datum]) -> Result<Datum, FuncError> {
    let separator = match args.first() {
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(Datum::Text(value)) => value,
        Some(other) => return Err(wrong_type("text", Some(other))),
    };
    let mut result = String::new();
    let mut wrote = false;
    for value in &args[1..] {
        push_concat_ws(value, separator, &mut result, &mut wrote);
    }
    Ok(Datum::Text(result))
}

/// Appends one `concat_ws` argument, flattening arrays.
fn push_concat_ws(value: &Datum, separator: &str, result: &mut String, wrote: &mut bool) {
    if value.is_null() {
        return;
    }
    if let Datum::Array(items) = value {
        for item in items {
            push_concat_ws(item, separator, result, wrote);
        }
        return;
    }
    if *wrote {
        result.push_str(separator);
    }
    result.push_str(&value.to_string());
    *wrote = true;
}

/// `position(substring, string)`, 1-based, 0 when not found.
fn position(args: &[Datum]) -> Result<Datum, FuncError> {
    find_position(text_arg(args, 1)?, text_arg(args, 0)?)
}

/// `strpos(string, substring)`, 1-based, 0 when not found.
fn strpos(args: &[Datum]) -> Result<Datum, FuncError> {
    find_position(text_arg(args, 0)?, text_arg(args, 1)?)
}

/// Returns the 1-based character position of `needle` in `haystack`.
fn find_position(haystack: &str, needle: &str) -> Result<Datum, FuncError> {
    match haystack.find(needle) {
        Some(offset) => char_count(haystack[..offset].chars().count() + 1),
        None => char_count(0),
    }
}

/// `split_part(text, delimiter, field)`.
///
/// Fields are 1-based. PostgreSQL rejects a field position less than 1.
fn split_part(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let delimiter = text_arg(args, 1)?;
    let field = int_arg(args, 2)?;
    if field == 0 {
        return Err(FuncError::InvalidArgument(
            "field position must not be zero".into(),
        ));
    }
    if delimiter.is_empty() {
        return Ok(Datum::Text(if field == 1 || field == -1 {
            text.to_owned()
        } else {
            String::new()
        }));
    }
    let part = if field > 0 {
        text.split(delimiter).nth(field as usize - 1).unwrap_or("")
    } else {
        let index = (i64::from(-field) - 1) as usize;
        text.rsplit(delimiter).nth(index).unwrap_or("")
    };
    Ok(Datum::Text(part.to_owned()))
}

/// The largest string `repeat`/`lpad`/`rpad` will build, matching
/// PostgreSQL's 1 GB allocation limit.
const MAX_STRING_BYTES: usize = 1 << 30;

/// `repeat(text, n)`.
fn repeat(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let count = int_arg(args, 1)?;
    if count <= 0 || text.is_empty() {
        return Ok(Datum::Text(String::new()));
    }
    let total = text
        .len()
        .checked_mul(count as usize)
        .filter(|total| *total <= MAX_STRING_BYTES)
        .ok_or_else(|| FuncError::Runtime {
            sqlstate: "54000",
            message: "requested length too large".into(),
        })?;
    let mut result = String::with_capacity(total);
    for _ in 0..count {
        result.push_str(text);
    }
    Ok(Datum::Text(result))
}

/// `reverse(text)`.
fn reverse(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(text_arg(args, 0)?.chars().rev().collect()))
}

/// `lpad(text, length)`.
fn lpad(args: &[Datum]) -> Result<Datum, FuncError> {
    pad(args, true, " ")
}

/// `lpad(text, length, fill)`.
fn lpad_with(args: &[Datum]) -> Result<Datum, FuncError> {
    pad(args, true, text_arg(args, 2)?)
}

/// `rpad(text, length)`.
fn rpad(args: &[Datum]) -> Result<Datum, FuncError> {
    pad(args, false, " ")
}

/// `rpad(text, length, fill)`.
fn rpad_with(args: &[Datum]) -> Result<Datum, FuncError> {
    pad(args, false, text_arg(args, 2)?)
}

/// Pads `text` to `length` characters on the left or right with `fill`.
fn pad(args: &[Datum], on_left: bool, fill: &str) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let length = int_arg(args, 1)?;
    if length <= 0 {
        return Ok(Datum::Text(String::new()));
    }
    let length = length as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() >= length {
        return Ok(Datum::Text(chars[..length].iter().collect()));
    }
    let fill: Vec<char> = fill.chars().collect();
    if fill.is_empty() {
        return Ok(Datum::Text(chars.into_iter().collect()));
    }
    let needed = length - chars.len();
    if needed > MAX_STRING_BYTES {
        return Err(FuncError::Runtime {
            sqlstate: "54000",
            message: "requested length too large".into(),
        });
    }
    let mut padding = String::with_capacity(needed);
    for index in 0..needed {
        padding.push(fill[index % fill.len()]);
    }
    let original: String = chars.into_iter().collect();
    Ok(Datum::Text(if on_left {
        format!("{padding}{original}")
    } else {
        format!("{original}{padding}")
    }))
}

/// `starts_with(text, prefix)`.
fn starts_with(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        text_arg(args, 0)?.starts_with(text_arg(args, 1)?),
    ))
}

/// Compares two text values bytewise, like PostgreSQL's
/// `internal_text_pattern_compare`.
fn text_pattern_order(args: &[Datum]) -> Result<Ordering, FuncError> {
    let left = text_arg(args, 0)?;
    let right = text_arg(args, 1)?;
    Ok(left.as_bytes().cmp(right.as_bytes()))
}

/// `text_pattern_lt(text, text)` / `~<~`.
fn text_pattern_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(text_pattern_order(args)? == Ordering::Less))
}

/// `text_pattern_le(text, text)` / `~<=~`.
fn text_pattern_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(text_pattern_order(args)? != Ordering::Greater))
}

/// `text_pattern_ge(text, text)` / `~>=~`.
fn text_pattern_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(text_pattern_order(args)? != Ordering::Less))
}

/// `text_pattern_gt(text, text)` / `~>~`.
fn text_pattern_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(text_pattern_order(args)? == Ordering::Greater))
}

/// Compares two bpchar values bytewise, ignoring trailing spaces like
/// PostgreSQL's `internal_bpchar_pattern_compare`.
fn bpchar_pattern_order(args: &[Datum]) -> Result<Ordering, FuncError> {
    let left = bpchar_text(args, 0)?;
    let right = bpchar_text(args, 1)?;
    Ok(left.as_bytes().cmp(right.as_bytes()))
}

/// `bpchar_pattern_lt(bpchar, bpchar)`.
fn bpchar_pattern_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(bpchar_pattern_order(args)? == Ordering::Less))
}

/// `bpchar_pattern_le(bpchar, bpchar)`.
fn bpchar_pattern_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(bpchar_pattern_order(args)? != Ordering::Greater))
}

/// `bpchar_pattern_ge(bpchar, bpchar)`.
fn bpchar_pattern_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(bpchar_pattern_order(args)? != Ordering::Less))
}

/// `bpchar_pattern_gt(bpchar, bpchar)`.
fn bpchar_pattern_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(bpchar_pattern_order(args)? == Ordering::Greater))
}

/// `bttext_pattern_cmp(text, text)`.
fn bttext_pattern_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = match text_pattern_order(args)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(result))
}

/// `chr(code)`.
fn chr(args: &[Datum]) -> Result<Datum, FuncError> {
    let code = int_arg(args, 0)?;
    if code < 0 {
        return Err(FuncError::InvalidArgument(
            "character number must be positive".into(),
        ));
    }
    if code == 0 {
        return Err(FuncError::Runtime {
            sqlstate: "54000",
            message: "null character not permitted".into(),
        });
    }
    if (code as u32) > 0x0010_FFFF {
        return Err(FuncError::Runtime {
            sqlstate: "54000",
            message: format!("requested character too large for encoding: {code}"),
        });
    }
    let code = code as u32;
    let character = char::from_u32(code).ok_or_else(|| FuncError::Runtime {
        sqlstate: "54000",
        // Surrogate code points are not valid Unicode scalar values.
        message: format!("requested character not valid for encoding: {code}"),
    })?;
    Ok(Datum::Text(character.to_string()))
}

/// `ascii(text)`.
fn ascii(args: &[Datum]) -> Result<Datum, FuncError> {
    let code = text_arg(args, 0)?
        .chars()
        .next()
        .map_or(0, |character| character as i32);
    Ok(Datum::Int4(code))
}

/// `quote_ident(text)`.
fn quote_ident(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(quote_identifier(text_arg(args, 0)?)))
}

/// Quotes an identifier only when PostgreSQL would.
pub(crate) fn quote_identifier(text: &str) -> String {
    let safe = !text.is_empty()
        && text
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_lowercase() || character == '_')
        && text.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '$'
        })
        && !is_keyword(text);
    if safe {
        text.to_owned()
    } else {
        format!("\"{}\"", text.replace('"', "\"\""))
    }
}

/// Whether a word is a SQL keyword that must be quoted as an identifier.
///
/// The list covers PostgreSQL's reserved words and the common non-reserved
/// keywords that appear in SQL text.
fn is_keyword(word: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "all",
        "analyse",
        "analyze",
        "and",
        "any",
        "array",
        "as",
        "asc",
        "asymmetric",
        "authorization",
        "between",
        "bigint",
        "binary",
        "bit",
        "boolean",
        "both",
        "case",
        "cast",
        "char",
        "character",
        "check",
        "coalesce",
        "collate",
        "column",
        "constraint",
        "create",
        "cross",
        "current_catalog",
        "current_date",
        "current_role",
        "current_schema",
        "current_time",
        "current_timestamp",
        "current_user",
        "dec",
        "decimal",
        "default",
        "deferrable",
        "desc",
        "distinct",
        "do",
        "else",
        "end",
        "except",
        "exists",
        "extract",
        "false",
        "fetch",
        "float",
        "for",
        "foreign",
        "freeze",
        "from",
        "full",
        "grant",
        "group",
        "having",
        "ilike",
        "in",
        "initially",
        "inner",
        "inout",
        "int",
        "integer",
        "intersect",
        "into",
        "is",
        "isnull",
        "join",
        "lateral",
        "leading",
        "left",
        "like",
        "limit",
        "localtime",
        "localtimestamp",
        "national",
        "natural",
        "nchar",
        "none",
        "not",
        "notnull",
        "null",
        "nullif",
        "numeric",
        "offset",
        "on",
        "only",
        "or",
        "order",
        "out",
        "outer",
        "overlaps",
        "overlay",
        "placing",
        "position",
        "precision",
        "primary",
        "real",
        "references",
        "returning",
        "right",
        "row",
        "select",
        "session_user",
        "setof",
        "similar",
        "smallint",
        "some",
        "substring",
        "symmetric",
        "table",
        "tablesample",
        "then",
        "time",
        "timestamp",
        "to",
        "trailing",
        "treat",
        "trim",
        "true",
        "union",
        "unique",
        "user",
        "using",
        "values",
        "varchar",
        "variadic",
        "verbose",
        "when",
        "where",
        "window",
        "with",
    ];
    KEYWORDS.binary_search(&word).is_ok()
}

/// `quote_literal(text)`.
fn quote_literal(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(quote_literal_text(text_arg(args, 0)?)))
}

/// Quotes a string literal the way PostgreSQL does.
pub(crate) fn quote_literal_text(text: &str) -> String {
    if text.contains('\\') {
        let escaped = text.replace('\\', "\\\\").replace('\'', "''");
        format!("E'{escaped}'")
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// `quote_nullable(text)`.
fn quote_nullable(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(match args.first() {
        Some(Datum::Null) | None => Datum::Text("NULL".to_owned()),
        Some(Datum::Text(text)) => Datum::Text(quote_literal_text(text)),
        Some(other) => return Err(wrong_type("text", Some(other))),
    })
}

/// `substring(text similar pattern escape escape)`.
fn substring_similar(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let escape = match text_arg(args, 2)? {
        "" => None,
        escape => {
            let mut characters = escape.chars();
            match (characters.next(), characters.next()) {
                (Some(escape), None) => Some(escape),
                _ => return Err(FuncError::InvalidArgument("invalid escape string".into())),
            }
        }
    };
    let source = similar_pattern_to_regex(pattern, escape)?;
    let regex =
        Regex::new(&source).map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    match regex.captures(text) {
        Some(captures) if captures.len() > 1 => Ok(captures
            .get(1)
            .map_or(Datum::Null, |group| Datum::Text(group.to_owned()))),
        Some(captures) => Ok(captures
            .get(0)
            .map_or(Datum::Null, |group| Datum::Text(group.to_owned()))),
        None => Ok(Datum::Null),
    }
}

/// Translates a `substring(... SIMILAR pattern ESCAPE escape)` pattern to an
/// anchored regular expression.
///
/// The escape character followed by a double quote toggles a capturing
/// group, as specified by SQL for this form of `substring`: the text matched
/// between the two markers is returned.
fn similar_pattern_to_regex(pattern: &str, escape: Option<char>) -> Result<String, FuncError> {
    let mut out = String::from("^(?:");
    let mut characters = pattern.chars();
    let mut in_class = false;
    let mut in_capture = false;
    while let Some(character) = characters.next() {
        if Some(character) == escape {
            match characters.next() {
                Some('"') if !in_class => {
                    if in_capture {
                        out.push(')');
                        in_capture = false;
                    } else {
                        out.push('(');
                        in_capture = true;
                    }
                }
                Some(literal) => push_regex_escaped(&mut out, literal),
                None => {
                    return Err(FuncError::InvalidArgument(
                        "pattern must not end with escape character".into(),
                    ));
                }
            }
        } else if in_class {
            if character == ']' {
                in_class = false;
            }
            out.push(character);
        } else {
            match character {
                '%' => out.push_str(".*"),
                '_' => out.push('.'),
                '[' => {
                    in_class = true;
                    out.push('[');
                }
                '(' => out.push_str("(?:"),
                '|' | '*' | '+' | '?' | ')' | ']' | '{' | '}' => out.push(character),
                other => push_regex_escaped(&mut out, other),
            }
        }
    }
    if in_capture {
        return Err(FuncError::InvalidArgument(
            "invalid SIMILAR TO pattern".into(),
        ));
    }
    out.push_str(")$");
    Ok(out)
}

/// Appends a character to a regex, escaping metacharacters.
fn push_regex_escaped(out: &mut String, character: char) {
    if matches!(
        character,
        '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
    ) {
        out.push('\\');
    }
    out.push(character);
}

/// `overlay(text placing text from int)`.
fn overlay(args: &[Datum]) -> Result<Datum, FuncError> {
    overlay_impl(args, None)
}

/// `overlay(text placing text from int for int)`.
fn overlay_with_length(args: &[Datum]) -> Result<Datum, FuncError> {
    overlay_impl(args, Some(int_arg(args, 3)?))
}

/// Replaces a span of `target` with `replacement`.
///
/// Mirrors PostgreSQL's `text_overlay`: a non-positive start is a substring
/// error, `start + length` must fit an `int4`, and the suffix is
/// `substring(target from start + length)` with the length unspecified.
/// A negative length is therefore legal and only moves the suffix start.
fn overlay_impl(args: &[Datum], length: Option<i32>) -> Result<Datum, FuncError> {
    let target = text_arg(args, 0)?;
    let replacement = text_arg(args, 1)?;
    let start = int_arg(args, 2)?;
    if start <= 0 {
        return Err(FuncError::Runtime {
            sqlstate: "22011",
            message: "negative substring length not allowed".into(),
        });
    }
    let replacement_len = i64::try_from(replacement.chars().count()).unwrap_or(i64::MAX);
    let count = length.map(i64::from).unwrap_or(replacement_len);
    let suffix_start = i64::from(start)
        .checked_add(count)
        .filter(|value| *value >= i64::from(i32::MIN) && *value <= i64::from(i32::MAX))
        .ok_or_else(|| FuncError::Runtime {
            sqlstate: "22003",
            message: "integer out of range".into(),
        })?;

    let characters: Vec<char> = target.chars().collect();

    // substring(target from 1 for start - 1)
    let prefix_len = usize::try_from(start - 1)
        .unwrap_or(usize::MAX)
        .min(characters.len());

    // substring(target from suffix_start), length unspecified: a start at or
    // before 1 reads from the beginning of the string.
    let suffix_skip = if suffix_start > 1 {
        usize::try_from(suffix_start - 1).unwrap_or(usize::MAX)
    } else {
        0
    }
    .min(characters.len());

    let mut out: String = characters[..prefix_len].iter().collect();
    out.push_str(replacement);
    out.extend(characters[suffix_skip..].iter());
    Ok(Datum::Text(out))
}

/// `translate(text, from, to)`.
fn translate(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let from: Vec<char> = text_arg(args, 1)?.chars().collect();
    let to: Vec<char> = text_arg(args, 2)?.chars().collect();
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match from.iter().position(|candidate| *candidate == character) {
            Some(index) => {
                if let Some(replacement) = to.get(index) {
                    out.push(*replacement);
                }
            }
            None => out.push(character),
        }
    }
    Ok(Datum::Text(out))
}

/// Returns whether a character can start a PostgreSQL identifier.
fn is_ident_start(character: char) -> bool {
    character == '_' || character.is_ascii_alphabetic() || !character.is_ascii()
}

/// Returns whether a character can continue a PostgreSQL identifier.
fn is_ident_cont(character: char) -> bool {
    is_ident_start(character) || character.is_ascii_digit() || character == '$'
}

/// Builds PostgreSQL's `parse_ident` error.
fn invalid_identifier(input: &str) -> FuncError {
    FuncError::InvalidArgument(format!("string is not a valid identifier: \"{input}\""))
}

/// `parse_ident(str)`: split at dots, defaulting to strict mode.
fn parse_ident(args: &[Datum]) -> Result<Datum, FuncError> {
    parse_ident_impl(text_arg(args, 0)?, true)
}

/// `parse_ident(str, strict)`.
fn parse_ident_strict(args: &[Datum]) -> Result<Datum, FuncError> {
    let input = text_arg(args, 0)?;
    let strict = match args.get(1) {
        Some(Datum::Bool(value)) => *value,
        other => return Err(wrong_type("boolean", other)),
    };
    parse_ident_impl(input, strict)
}

/// Shared implementation of `parse_ident`.
fn parse_ident_impl(input: &str, strict: bool) -> Result<Datum, FuncError> {
    let chars: Vec<char> = input.chars().collect();
    let mut index = 0usize;
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    let mut names = Vec::new();
    loop {
        let mut parsed = false;
        if index < chars.len() && chars[index] == '"' {
            index += 1;
            let mut name = String::new();
            let mut closed = false;
            while index < chars.len() {
                if chars[index] == '"' {
                    if index + 1 < chars.len() && chars[index + 1] == '"' {
                        name.push('"');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    closed = true;
                    break;
                }
                name.push(chars[index]);
                index += 1;
            }
            if !closed || name.is_empty() {
                return Err(invalid_identifier(input));
            }
            names.push(Datum::Text(name));
            parsed = true;
        } else if index < chars.len() && is_ident_start(chars[index]) {
            let start = index;
            while index < chars.len() && is_ident_cont(chars[index]) {
                index += 1;
            }
            let part: String = chars[start..index]
                .iter()
                .map(|character| character.to_ascii_lowercase())
                .collect();
            names.push(Datum::Text(part));
            parsed = true;
        }

        if !parsed {
            return Err(invalid_identifier(input));
        }

        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index < chars.len() && chars[index] == '.' {
            index += 1;
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
        } else if index >= chars.len() {
            break;
        } else if strict {
            return Err(invalid_identifier(input));
        } else {
            break;
        }
    }
    Ok(Datum::Array(names))
}

/// Reads `count` hexadecimal digits starting at `index`.
fn read_hex_digits(chars: &[char], index: &mut usize, count: usize) -> Option<u32> {
    let mut value = 0u32;
    for offset in 0..count {
        let digit = chars.get(*index + offset)?.to_digit(16)?;
        value = value * 16 + digit;
    }
    *index += count;
    Some(value)
}

/// Returns whether `chars[start..start + count]` are all hexadecimal digits.
fn has_hex_digits(chars: &[char], start: usize, count: usize) -> bool {
    start + count <= chars.len()
        && chars[start..start + count]
            .iter()
            .all(|character| character.is_ascii_hexdigit())
}

/// Builds the error for an invalid Unicode escape.
fn invalid_unicode_escape() -> FuncError {
    FuncError::InvalidArgument("invalid Unicode escape".into())
}

/// Builds the error for an invalid surrogate pair.
fn invalid_surrogate_pair() -> FuncError {
    FuncError::InvalidArgument("invalid Unicode surrogate pair".into())
}

/// Evaluates Unicode escapes in `input`.
fn unescape_unistr(input: &str) -> Result<String, FuncError> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    let mut pair_first: Option<u32> = None;
    while index < chars.len() {
        if chars[index] != '\\' {
            if pair_first.is_some() {
                return Err(invalid_surrogate_pair());
            }
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if index + 1 < chars.len() && chars[index + 1] == '\\' {
            if pair_first.is_some() {
                return Err(invalid_surrogate_pair());
            }
            out.push('\\');
            index += 2;
            continue;
        }

        let (escape_start, digits) = if has_hex_digits(&chars, index + 1, 4) {
            (index + 1, 4)
        } else if index + 1 < chars.len()
            && chars[index + 1] == 'u'
            && has_hex_digits(&chars, index + 2, 4)
        {
            (index + 2, 4)
        } else if index + 1 < chars.len()
            && chars[index + 1] == '+'
            && has_hex_digits(&chars, index + 2, 6)
        {
            (index + 2, 6)
        } else if index + 1 < chars.len()
            && chars[index + 1] == 'U'
            && has_hex_digits(&chars, index + 2, 8)
        {
            (index + 2, 8)
        } else {
            return Err(invalid_unicode_escape());
        };

        let mut cursor = escape_start;
        let code =
            read_hex_digits(&chars, &mut cursor, digits).ok_or_else(invalid_unicode_escape)?;
        index = cursor;

        if code == 0 || code > 0x10FFFF {
            return Err(FuncError::InvalidArgument(format!(
                "invalid Unicode code point: {code:04X}"
            )));
        }
        let is_first = (0xD800..=0xDBFF).contains(&code);
        let is_second = (0xDC00..=0xDFFF).contains(&code);
        let resolved = if let Some(first) = pair_first.take() {
            if !is_second {
                return Err(invalid_surrogate_pair());
            }
            ((first & 0x3FF) << 10) + 0x10000 + (code & 0x3FF)
        } else if is_second {
            return Err(invalid_surrogate_pair());
        } else {
            code
        };
        if is_first {
            pair_first = Some(resolved);
        } else {
            let character = char::from_u32(resolved).ok_or_else(invalid_surrogate_pair)?;
            out.push(character);
        }
    }
    if pair_first.is_some() {
        return Err(invalid_surrogate_pair());
    }
    Ok(out)
}

/// `unistr(text)`.
fn unistr(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(unescape_unistr(text_arg(args, 0)?)?))
}

/// `to_hex(int4)`.
fn to_hex_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(format!("{:x}", int_arg(args, 0)? as u32)))
}

/// `to_hex(int8)`.
fn to_hex_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Int8(value)) => Ok(Datum::Text(format!("{:x}", *value as u64))),
        other => Err(wrong_type("bigint", other)),
    }
}

/// `to_bin(int4)`: the base-2 digits of the 32-bit two's complement value.
fn to_bin_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(format!("{:b}", int_arg(args, 0)? as u32)))
}

/// `to_bin(int8)`: the base-2 digits of the 64-bit two's complement value.
fn to_bin_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Int8(value)) => Ok(Datum::Text(format!("{:b}", *value as u64))),
        other => Err(wrong_type("bigint", other)),
    }
}

/// `to_oct(int4)`: the base-8 digits of the 32-bit two's complement value.
fn to_oct_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(format!("{:o}", int_arg(args, 0)? as u32)))
}

/// `to_oct(int8)`: the base-8 digits of the 64-bit two's complement value.
fn to_oct_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Int8(value)) => Ok(Datum::Text(format!("{:o}", *value as u64))),
        other => Err(wrong_type("bigint", other)),
    }
}

#[cfg(test)]
mod tests {
    use rusty_types::datum::Datum;

    use super::chr;

    #[test]
    fn chr_zero_reports_null_character_not_permitted() {
        let err = chr(&[Datum::Int4(0)]).expect_err("chr(0)");
        assert_eq!(err.sqlstate(), "54000");
        assert_eq!(err.to_string(), "null character not permitted");
    }

    #[test]
    fn chr_negative_reports_invalid_parameter_value() {
        let err = chr(&[Datum::Int4(-1)]).expect_err("negative chr");
        assert_eq!(err.sqlstate(), "22023");
        assert_eq!(err.to_string(), "character number must be positive");
    }

    #[test]
    fn chr_surrogate_reports_not_valid_for_encoding() {
        let err = chr(&[Datum::Int4(55_296)]).expect_err("surrogate chr");
        assert_eq!(err.sqlstate(), "54000");
        assert_eq!(
            err.to_string(),
            "requested character not valid for encoding: 55296"
        );
    }

    #[test]
    fn chr_too_large_reports_too_large_for_encoding() {
        let err = chr(&[Datum::Int4(1_114_112)]).expect_err("too large chr");
        assert_eq!(err.sqlstate(), "54000");
        assert_eq!(
            err.to_string(),
            "requested character too large for encoding: 1114112"
        );
    }
}
