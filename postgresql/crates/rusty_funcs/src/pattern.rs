//! Pattern-matching functions: `LIKE`, `SIMILAR TO` and POSIX regular
//! expressions.

use rusty_regex::{Captures, Regex, similar_to_regex_with_escape};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_INT4, OID_NAME, OID_TEXT};

use crate::encoding::like_with_escape;
use crate::error::FuncError;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{Registry, scalar};

/// Registers pattern-matching functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let text_text = &[OID_TEXT, OID_TEXT];
    let text_text_text = &[OID_TEXT, OID_TEXT, OID_TEXT];

    for name in ["like", "textlike", "~~"] {
        scalar(registry, name, text_text, OID_BOOL, true, like)?;
    }
    for name in ["ilike", "texticlike", "~~*"] {
        scalar(registry, name, text_text, OID_BOOL, true, ilike)?;
    }
    for name in ["notlike", "textnlike", "!~~"] {
        scalar(registry, name, text_text, OID_BOOL, true, notlike)?;
    }
    for name in ["texticnlike", "!~~*"] {
        scalar(registry, name, text_text, OID_BOOL, true, notilike)?;
    }
    let bpchar_text = &[OID_BPCHAR, OID_TEXT];
    for (name, function) in [
        ("bpcharlike", bpcharlike as crate::function::ScalarFn),
        ("bpchariclike", bpchariclike),
        ("bpcharnlike", bpcharnlike),
        ("bpcharicnlike", bpcharicnlike),
    ] {
        scalar(registry, name, bpchar_text, OID_BOOL, true, function)?;
    }
    let name_text = &[OID_NAME, OID_TEXT];
    for (name, function) in [
        ("namelike", namelike as crate::function::ScalarFn),
        ("nameiclike", nameiclike),
        ("namenlike", namenlike),
        ("nameicnlike", nameicnlike),
    ] {
        scalar(registry, name, name_text, OID_BOOL, true, function)?;
    }
    let bytea_pair = &[OID_BYTEA, OID_BYTEA];
    for (name, function) in [
        ("bytealike", bytealike as crate::function::ScalarFn),
        ("byteanlike", byteanlike),
    ] {
        scalar(registry, name, bytea_pair, OID_BOOL, true, function)?;
    }
    scalar(
        registry,
        "like_escape",
        text_text_text,
        OID_BOOL,
        true,
        like_escape,
    )?;
    scalar(
        registry,
        "ilike_escape",
        text_text_text,
        OID_BOOL,
        true,
        ilike_escape,
    )?;
    scalar(
        registry,
        "similar_to",
        text_text,
        OID_BOOL,
        true,
        similar_to,
    )?;
    scalar(
        registry,
        "notsimilar_to",
        text_text,
        OID_BOOL,
        true,
        notsimilar_to,
    )?;
    scalar(
        registry,
        "similar_to_escape",
        text_text_text,
        OID_BOOL,
        true,
        similar_to_escape,
    )?;
    scalar(
        registry,
        "similar_escape",
        text_text,
        OID_TEXT,
        false,
        similar_escape,
    )?;

    for name in ["textregexeq", "~"] {
        scalar(registry, name, text_text, OID_BOOL, true, textregexeq)?;
    }
    for name in ["texticregexeq", "~*"] {
        scalar(registry, name, text_text, OID_BOOL, true, texticregexeq)?;
    }
    for name in ["textregexne", "!~"] {
        scalar(registry, name, text_text, OID_BOOL, true, textregexne)?;
    }
    for name in ["texticregexne", "!~*"] {
        scalar(registry, name, text_text, OID_BOOL, true, texticregexne)?;
    }
    for (name, function) in [
        ("bpcharregexeq", bpcharregexeq as crate::function::ScalarFn),
        ("bpcharregexne", bpcharregexne),
        ("bpcharicregexeq", bpcharicregexeq),
        ("bpcharicregexne", bpcharicregexne),
    ] {
        scalar(registry, name, bpchar_text, OID_BOOL, true, function)?;
    }
    for (name, function) in [
        ("nameregexeq", nameregexeq as crate::function::ScalarFn),
        ("nameregexne", nameregexne),
        ("nameicregexeq", nameicregexeq),
        ("nameicregexne", nameicregexne),
    ] {
        scalar(registry, name, name_text, OID_BOOL, true, function)?;
    }

    let replace_args = &[OID_TEXT, OID_TEXT, OID_TEXT];
    let replace_flags = &[OID_TEXT, OID_TEXT, OID_TEXT, OID_TEXT];
    scalar(
        registry,
        "regexp_replace",
        replace_args,
        OID_TEXT,
        true,
        regexp_replace,
    )?;
    scalar(
        registry,
        "regexp_replace",
        replace_flags,
        OID_TEXT,
        true,
        regexp_replace_flags,
    )?;
    scalar(
        registry,
        "regexp_replace",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        regexp_replace_start,
    )?;
    scalar(
        registry,
        "regexp_replace",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4, OID_TEXT],
        OID_TEXT,
        true,
        regexp_replace_start_flags,
    )?;
    scalar(
        registry,
        "regexp_replace",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        regexp_replace_start_n,
    )?;
    scalar(
        registry,
        "regexp_replace",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4, OID_INT4, OID_TEXT],
        OID_TEXT,
        true,
        regexp_replace_start_n_flags,
    )?;

    let match_args = &[OID_TEXT, OID_TEXT];
    let match_flags = &[OID_TEXT, OID_TEXT, OID_TEXT];
    scalar(
        registry,
        "regexp_match",
        match_args,
        OID_TEXT_ARRAY,
        true,
        regexp_match,
    )?;
    scalar(
        registry,
        "regexp_match",
        match_flags,
        OID_TEXT_ARRAY,
        true,
        regexp_match_flags,
    )?;
    scalar(
        registry,
        "regexp_matches",
        match_args,
        OID_TEXT_ARRAY,
        true,
        regexp_matches,
    )?;
    scalar(
        registry,
        "regexp_matches",
        match_flags,
        OID_TEXT_ARRAY,
        true,
        regexp_matches_flags,
    )?;
    scalar(
        registry,
        "regexp_split_to_array",
        match_args,
        OID_TEXT_ARRAY,
        true,
        regexp_split_to_array,
    )?;
    scalar(
        registry,
        "regexp_split_to_array",
        match_flags,
        OID_TEXT_ARRAY,
        true,
        regexp_split_to_array_flags,
    )?;
    scalar(
        registry,
        "regexp_split_to_table",
        match_args,
        OID_TEXT_ARRAY,
        true,
        regexp_split_to_table,
    )?;
    scalar(
        registry,
        "regexp_split_to_table",
        match_flags,
        OID_TEXT_ARRAY,
        true,
        regexp_split_to_table_flags,
    )?;
    scalar(
        registry,
        "substring",
        text_text,
        OID_TEXT,
        true,
        substring_pattern,
    )?;
    scalar(
        registry,
        "regexp_count",
        &[OID_TEXT, OID_TEXT],
        OID_INT4,
        true,
        regexp_count,
    )?;
    scalar(
        registry,
        "regexp_count",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_INT4,
        true,
        regexp_count_flags,
    )?;
    scalar(
        registry,
        "regexp_count",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4],
        OID_INT4,
        true,
        regexp_count_flags_start,
    )?;
    scalar(
        registry,
        "regexp_count",
        &[OID_TEXT, OID_TEXT, OID_INT4],
        OID_INT4,
        true,
        regexp_count_start,
    )?;
    scalar(
        registry,
        "regexp_count",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_TEXT],
        OID_INT4,
        true,
        regexp_count_start_flags,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT],
        OID_INT4,
        true,
        regexp_instr,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_INT4,
        true,
        regexp_instr_flags,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4],
        OID_INT4,
        true,
        regexp_instr_flags_start,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4, OID_INT4],
        OID_INT4,
        true,
        regexp_instr_flags_nth,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_INT4],
        OID_INT4,
        true,
        regexp_instr_start,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4],
        OID_INT4,
        true,
        regexp_instr_start_nth,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4, OID_INT4],
        OID_INT4,
        true,
        regexp_instr_start_nth_endoption,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4, OID_INT4, OID_TEXT],
        OID_INT4,
        true,
        regexp_instr_start_nth_endoption_flags,
    )?;
    scalar(
        registry,
        "regexp_instr",
        &[
            OID_TEXT,
            OID_TEXT,
            OID_INT4,
            OID_INT4,
            OID_INT4,
            OID_TEXT,
            OID_INT4,
        ],
        OID_INT4,
        true,
        regexp_instr_start_nth_endoption_flags_subexpr,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT,
        true,
        regexp_substr,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_TEXT,
        true,
        regexp_substr_flags,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        regexp_substr_flags_start,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        regexp_substr_start,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4],
        OID_TEXT,
        true,
        regexp_substr_start_nth,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4, OID_TEXT],
        OID_TEXT,
        true,
        regexp_substr_start_nth_flags,
    )?;
    scalar(
        registry,
        "regexp_substr",
        &[OID_TEXT, OID_TEXT, OID_INT4, OID_INT4, OID_TEXT, OID_INT4],
        OID_TEXT,
        true,
        regexp_substr_start_nth_flags_subexpr,
    )?;
    scalar(
        registry,
        "regexp_like",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        regexp_like,
    )?;
    scalar(
        registry,
        "regexp_like",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        regexp_like_flags,
    )?;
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

/// Parses an optional escape argument: empty means no escape.
fn escape_arg(args: &[Datum], index: usize) -> Result<Option<char>, FuncError> {
    let text = text_arg(args, index)?;
    let mut characters = text.chars();
    match (characters.next(), characters.next()) {
        (None, _) => Ok(None),
        (Some(escape), None) => Ok(Some(escape)),
        _ => Err(FuncError::InvalidEscapeSequence(
            "invalid escape string".into(),
        )),
    }
}

/// Rejects a `LIKE`/`SIMILAR TO` pattern that ends with the escape character.
fn check_trailing_escape(pattern: &str, escape: Option<char>) -> Result<(), FuncError> {
    let Some(escape) = escape else {
        return Ok(());
    };
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        if character == escape && characters.next().is_none() {
            return Err(FuncError::InvalidEscapeSequence(
                "LIKE pattern must not end with escape character".into(),
            ));
        }
    }
    Ok(())
}

/// Matches with `LIKE`/`ILIKE`, optionally with a custom escape.
fn like_impl(
    args: &[Datum],
    case_insensitive: bool,
    explicit_escape: bool,
) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let escape = if explicit_escape {
        escape_arg(args, 2)?
    } else {
        Some('\\')
    };
    check_trailing_escape(pattern, escape)?;
    Ok(Datum::Bool(like_with_escape(
        text,
        pattern,
        escape,
        case_insensitive,
    )))
}

/// Matches a non-text string type (bpchar or name) against a text pattern.
fn typed_like_impl(
    args: &[Datum],
    case_insensitive: bool,
    truncate_at_nul: bool,
) -> Result<Datum, FuncError> {
    let value = text_arg(args, 0)?;
    let value = if truncate_at_nul {
        value.split('\0').next().unwrap_or("")
    } else {
        value
    };
    let pattern = text_arg(args, 1)?;
    let escape = Some('\\');
    check_trailing_escape(pattern, escape)?;
    Ok(Datum::Bool(like_with_escape(
        value,
        pattern,
        escape,
        case_insensitive,
    )))
}

/// `bpcharlike(bpchar, text)`.
fn bpcharlike(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_like_impl(args, false, false)
}

/// `bpchariclike(bpchar, text)`.
fn bpchariclike(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_like_impl(args, true, false)
}

/// `bpcharnlike(bpchar, text)`.
fn bpcharnlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(bpcharlike(args)?)
}

/// `bpcharicnlike(bpchar, text)`.
fn bpcharicnlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(bpchariclike(args)?)
}

/// `namelike(name, text)`.
fn namelike(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_like_impl(args, false, true)
}

/// `nameiclike(name, text)`.
fn nameiclike(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_like_impl(args, true, true)
}

/// `namenlike(name, text)`.
fn namenlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(namelike(args)?)
}

/// `nameicnlike(name, text)`.
fn nameicnlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(nameiclike(args)?)
}

/// Maps a byte string to a one-character-per-byte string so that the text
/// matcher operates on raw bytes, like PostgreSQL's single-byte `bytealike`.
fn bytes_to_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// `bytealike(bytea, bytea)`.
fn bytealike(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = bytea_arg(args, 0)?;
    let pattern = bytea_arg(args, 1)?;
    let pattern_text = bytes_to_latin1(pattern);
    let escape = Some('\\');
    check_trailing_escape(&pattern_text, escape)?;
    Ok(Datum::Bool(like_with_escape(
        &bytes_to_latin1(value),
        &pattern_text,
        escape,
        false,
    )))
}

/// `byteanlike(bytea, bytea)`.
fn byteanlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(bytealike(args)?)
}

/// Extracts a `bytea` argument.
fn bytea_arg<'a>(args: &'a [Datum], index: usize) -> Result<&'a [u8], FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(value)) => Ok(value),
        other => Err(wrong_type("bytea", other)),
    }
}

/// `like(text, pattern)`.
fn like(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl(args, false, false)
}

/// `ilike(text, pattern)`.
fn ilike(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl(args, true, false)
}

/// `notlike(text, pattern)`.
fn notlike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(like(args)?)
}

/// `texticnlike(text, pattern)`.
fn notilike(args: &[Datum]) -> Result<Datum, FuncError> {
    negate(ilike(args)?)
}

/// Negates a boolean result, propagating NULL.
fn negate(value: Datum) -> Result<Datum, FuncError> {
    Ok(match value {
        Datum::Bool(result) => Datum::Bool(!result),
        other => other,
    })
}

/// `like_escape(text, pattern, escape)`.
fn like_escape(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl(args, false, true)
}

/// `ilike_escape(text, pattern, escape)`.
fn ilike_escape(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl(args, true, true)
}

/// Matches with `SIMILAR TO`, optionally with a custom escape.
fn similar_impl(args: &[Datum], explicit_escape: bool) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let escape = if explicit_escape {
        escape_arg(args, 2)?
    } else {
        Some('\\')
    };
    let source = similar_to_regex_with_escape(pattern, escape).map_err(|error| {
        let message = error.to_string();
        FuncError::InvalidEscapeSequence(
            message
                .strip_prefix("invalid regular expression: ")
                .unwrap_or(&message)
                .to_owned(),
        )
    })?;
    let regex = Regex::new(&source)
        .map_err(|error| FuncError::InvalidRegularExpression(error.to_string()))?;
    Ok(Datum::Bool(regex.is_match(text)))
}

/// `similar_to(text, pattern)`.
fn similar_to(args: &[Datum]) -> Result<Datum, FuncError> {
    similar_impl(args, false)
}

/// `notsimilar_to(text, pattern)`.
fn notsimilar_to(args: &[Datum]) -> Result<Datum, FuncError> {
    similar_impl(args, false).and_then(negate)
}

/// `similar_to_escape(text, pattern, escape)`.
fn similar_to_escape(args: &[Datum]) -> Result<Datum, FuncError> {
    similar_impl(args, true)
}

/// `similar_escape(pattern, escape)`: translates a SQL `SIMILAR TO` pattern
/// into the anchored POSIX regular expression PostgreSQL's regex engine uses.
///
/// A NULL pattern yields NULL. A NULL escape means the default backslash, as
/// in `similar_escape_internal`; an empty escape disables escaping.
fn similar_escape(args: &[Datum]) -> Result<Datum, FuncError> {
    let pattern = match args.first() {
        Some(Datum::Text(pattern)) => pattern,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        other => return Err(wrong_type("text", other)),
    };
    let escape = match args.get(1) {
        Some(Datum::Text(escape)) => {
            let mut characters = escape.chars();
            match characters.next() {
                None => None,
                Some(character) if characters.next().is_none() => Some(character),
                Some(_) => {
                    return Err(FuncError::InvalidEscapeSequence(
                        "invalid escape string".to_owned(),
                    ));
                }
            }
        }
        Some(Datum::Null) | None => Some('\\'),
        other => return Err(wrong_type("text", other)),
    };
    let regex = similar_to_regex_with_escape(pattern, escape).map_err(|error| {
        let message = error.to_string();
        FuncError::InvalidEscapeSequence(
            message
                .strip_prefix("invalid regular expression: ")
                .unwrap_or(&message)
                .to_owned(),
        )
    })?;
    Ok(Datum::Text(regex))
}

/// Regular-expression flags parsed from the SQL flag string.
#[derive(Clone, Copy, Debug, Default)]
struct RegexFlags {
    /// Replace every match (`g`).
    global: bool,
    /// Match case-insensitively (`i`).
    ignore_case: bool,
}

/// Parses a PostgreSQL regular-expression flag string.
fn parse_flags(flags: &str) -> Result<RegexFlags, FuncError> {
    let mut parsed = RegexFlags::default();
    for flag in flags.chars() {
        match flag {
            'g' => parsed.global = true,
            'i' => parsed.ignore_case = true,
            'n' | 'm' | 's' | 'x' => {
                return Err(FuncError::Unsupported(format!(
                    "regular expression option \"{flag}\" is not supported"
                )));
            }
            other => {
                return Err(FuncError::InvalidArgument(format!(
                    "invalid regular expression option: \"{other}\""
                )));
            }
        }
    }
    Ok(parsed)
}

/// Compiles a pattern, mapping engine errors to function errors.
fn compile(pattern: &str, ignore_case: bool) -> Result<Regex, FuncError> {
    Regex::new_with_flags(pattern, ignore_case)
        .map_err(|error| FuncError::InvalidRegularExpression(error.to_string()))
}

/// Matches `text` against `pattern` (`~`, `~*`, `!~`, `!~*`).
fn regex_is_match(args: &[Datum], ignore_case: bool, negate: bool) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    regex_matches(text, pattern, ignore_case, negate)
}

/// Matches one string against a PostgreSQL regular expression.
fn regex_matches(
    text: &str,
    pattern: &str,
    ignore_case: bool,
    negate: bool,
) -> Result<Datum, FuncError> {
    let matched = compile(pattern, ignore_case)?.is_match(text);
    Ok(Datum::Bool(matched != negate))
}

/// Matches a non-text string type (`bpchar` or `name`) against a text pattern.
fn typed_regex_impl(
    args: &[Datum],
    ignore_case: bool,
    negate: bool,
    truncate_at_nul: bool,
) -> Result<Datum, FuncError> {
    let value = text_arg(args, 0)?;
    let value = if truncate_at_nul {
        value.split('\0').next().unwrap_or("")
    } else {
        value
    };
    let pattern = text_arg(args, 1)?;
    regex_matches(value, pattern, ignore_case, negate)
}

/// `bpcharregexeq(bpchar, text)`.
fn bpcharregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, false, false, false)
}

/// `bpcharregexne(bpchar, text)`.
fn bpcharregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, false, true, false)
}

/// `bpcharicregexeq(bpchar, text)`.
fn bpcharicregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, true, false, false)
}

/// `bpcharicregexne(bpchar, text)`.
fn bpcharicregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, true, true, false)
}

/// `nameregexeq(name, text)`.
fn nameregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, false, false, true)
}

/// `nameregexne(name, text)`.
fn nameregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, false, true, true)
}

/// `nameicregexeq(name, text)`.
fn nameicregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, true, false, true)
}

/// `nameicregexne(name, text)`.
fn nameicregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    typed_regex_impl(args, true, true, true)
}

/// `textregexeq(text, pattern)` / `~`.
fn textregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    regex_is_match(args, false, false)
}

/// `texticregexeq(text, pattern)` / `~*`.
fn texticregexeq(args: &[Datum]) -> Result<Datum, FuncError> {
    regex_is_match(args, true, false)
}

/// `textregexne(text, pattern)` / `!~`.
fn textregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    regex_is_match(args, false, true)
}

/// `texticregexne(text, pattern)` / `!~*`.
fn texticregexne(args: &[Datum]) -> Result<Datum, FuncError> {
    regex_is_match(args, true, true)
}

/// Expands `\1`-style backreferences in a replacement string.
fn expand_replacement(replacement: &str, captures: &Captures) -> String {
    let mut out = String::with_capacity(replacement.len());
    let mut characters = replacement.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match characters.next() {
            Some('&') => out.push_str(captures.get(0).unwrap_or("")),
            Some(digit @ '1'..='9') => {
                let group = digit as usize - '0' as usize;
                out.push_str(captures.get(group).unwrap_or(""));
            }
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Replaces regular-expression matches in `text`.
fn replace_impl(
    args: &[Datum],
    start: i32,
    nth: Option<i32>,
    flags: RegexFlags,
) -> Result<Datum, FuncError> {
    validate_start(start)?;
    if let Some(n) = nth {
        validate_nth(n)?;
    }
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let replacement = text_arg(args, 2)?;
    let regex = compile(pattern, flags.ignore_case)?;
    let start_offset = start_offset(text, start);
    let replace_all = match nth {
        Some(0) => true,
        Some(_) => false,
        None => flags.global,
    };
    let target = match nth {
        Some(n) if n > 0 => Some(n as usize),
        _ => None,
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start_offset]);
    let mut position = start_offset;
    let mut match_count = 0usize;
    while position <= text.len() {
        let Some(found) = regex.find(&text[position..]) else {
            break;
        };
        let start = position + found.start;
        let end = position + found.end;
        out.push_str(&text[position..start]);
        match_count += 1;
        let should_replace = target.is_none_or(|n| n == match_count);
        if should_replace {
            let captures = regex.captures(&text[position..]).ok_or_else(|| {
                FuncError::InvalidArgument("regular expression failed to match".into())
            })?;
            out.push_str(&expand_replacement(replacement, &captures));
        } else {
            out.push_str(&text[start..end]);
        }
        if let Some(target) = target {
            if match_count >= target {
                position = end;
                break;
            }
        } else if !replace_all {
            position = end;
            break;
        }
        if found.start == found.end {
            if start == text.len() {
                position = start;
                break;
            }
            let character = text[start..].chars().next().unwrap_or(' ');
            out.push_str(&text[start..start + character.len_utf8()]);
            position = start + character.len_utf8();
        } else {
            position = end;
        }
    }
    out.push_str(&text[position.min(text.len())..]);
    Ok(Datum::Text(out))
}

/// Rejects a non-positive `start` position.
fn validate_start(start: i32) -> Result<(), FuncError> {
    if start < 1 {
        return Err(FuncError::InvalidArgument(format!(
            "invalid value for parameter \"start\": {start}"
        )));
    }
    Ok(())
}

/// Builds the error PostgreSQL reports for an out-of-range match number.
fn invalid_nth(n: i32) -> FuncError {
    FuncError::InvalidArgument(format!("invalid value for parameter \"n\": {n}"))
}

/// Rejects a negative match number `n` for `regexp_replace`.
///
/// Zero is accepted by `regexp_replace`, where it selects every match.
fn validate_nth(n: i32) -> Result<(), FuncError> {
    if n < 0 {
        return Err(invalid_nth(n));
    }
    Ok(())
}

/// Rejects a non-positive match number `n` for `regexp_substr`/`regexp_instr`.
fn validate_nth_positive(n: i32) -> Result<(), FuncError> {
    if n < 1 {
        return Err(invalid_nth(n));
    }
    Ok(())
}

/// `regexp_replace(text, pattern, replacement)`.
fn regexp_replace(args: &[Datum]) -> Result<Datum, FuncError> {
    replace_impl(args, 1, None, RegexFlags::default())
}

/// `regexp_replace(text, pattern, replacement, flags)`.
fn regexp_replace_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 3)?)?;
    replace_impl(args, 1, None, flags)
}

/// `regexp_replace(text, pattern, replacement, start)`.
fn regexp_replace_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 3);
    replace_impl(args, start, None, RegexFlags::default())
}

/// `regexp_replace(text, pattern, replacement, start, flags)`.
fn regexp_replace_start_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 3);
    let flags = parse_flags(text_arg(args, 4)?)?;
    replace_impl(args, start, None, flags)
}

/// `regexp_replace(text, pattern, replacement, start, N)`.
fn regexp_replace_start_n(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 3);
    let n = nth_arg(args, 4);
    replace_impl(args, start, Some(n), RegexFlags::default())
}

/// `regexp_replace(text, pattern, replacement, start, N, flags)`.
fn regexp_replace_start_n_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 3);
    let n = nth_arg(args, 4);
    let flags = parse_flags(text_arg(args, 5)?)?;
    replace_impl(args, start, Some(n), flags)
}

/// Builds the text array of captures PostgreSQL returns for `regexp_match`.
fn captures_array(captures: &Captures) -> Datum {
    let groups: Vec<usize> = if captures.len() <= 1 {
        vec![0]
    } else {
        (1..captures.len()).collect()
    };
    Datum::Array(
        groups
            .into_iter()
            .map(|group| match captures.get(group) {
                Some(text) => Datum::Text(text.to_owned()),
                None => Datum::Null,
            })
            .collect(),
    )
}

/// Runs `regexp_match` and returns `NULL` when there is no match.
fn match_impl(args: &[Datum], flags: RegexFlags) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let regex = compile(pattern, flags.ignore_case)?;
    match regex.captures(text) {
        Some(captures) => Ok(captures_array(&captures)),
        None => Ok(Datum::Null),
    }
}

/// `regexp_match(text, pattern)`.
fn regexp_match(args: &[Datum]) -> Result<Datum, FuncError> {
    match_impl(args, RegexFlags::default())
}

/// `regexp_match(text, pattern, flags)`.
fn regexp_match_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    match_impl(args, flags)
}

/// `regexp_matches(text, pattern)`: a set-returning function, which the
/// scalar registry cannot represent.
fn regexp_matches(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(unsupported_matches())
}

/// `regexp_matches(text, pattern, flags)`.
fn regexp_matches_flags(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(unsupported_matches())
}

/// The error returned by the `regexp_matches` stub.
fn unsupported_matches() -> FuncError {
    FuncError::Unsupported(
        "regexp_matches returns a set of rows, which the scalar registry cannot represent".into(),
    )
}

/// Splits `text` by regular-expression matches.
fn split_impl(args: &[Datum], flags: RegexFlags) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let parts: Vec<String> = if pattern.is_empty() {
        text.chars().map(String::from).collect()
    } else {
        let regex = compile(pattern, flags.ignore_case)?;
        let mut parts = Vec::new();
        let mut last = 0;
        for found in regex.find_iter(text) {
            if found.start < last {
                continue;
            }
            parts.push(text[last..found.start].to_owned());
            last = found.end;
        }
        parts.push(text[last..].to_owned());
        parts
    };
    Ok(Datum::Array(parts.into_iter().map(Datum::Text).collect()))
}

/// `regexp_split_to_array(text, pattern)`.
fn regexp_split_to_array(args: &[Datum]) -> Result<Datum, FuncError> {
    split_impl(args, RegexFlags::default())
}

/// `regexp_split_to_array(text, pattern, flags)`.
fn regexp_split_to_array_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    split_impl(args, flags)
}

/// `regexp_split_to_table(text, pattern)`.
///
/// The registry has no row protocol, so the split parts are returned as a
/// `text[]`.
fn regexp_split_to_table(args: &[Datum]) -> Result<Datum, FuncError> {
    split_impl(args, RegexFlags::default())
}

/// `regexp_split_to_table(text, pattern, flags)`.
fn regexp_split_to_table_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    split_impl(args, flags)
}

/// `substring(text from pattern)`: the first capture group, or the whole
/// match when the pattern has no groups.
fn substring_pattern(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let regex = compile(pattern, false)?;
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

/// Parses optional flags, defaulting to none.
fn flags_arg(args: &[Datum], index: usize) -> Result<RegexFlags, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(RegexFlags::default()),
        Some(Datum::Text(flags)) => parse_flags(flags),
        Some(other) => Err(wrong_type("text", Some(other))),
    }
}

/// Parses an optional 1-based start position, defaulting to 1.
fn start_arg(args: &[Datum], index: usize) -> i32 {
    match args.get(index) {
        Some(Datum::Int4(value)) => *value,
        _ => 1,
    }
}

/// Parses an optional integer argument with a default.
fn int_arg(args: &[Datum], index: usize, default: i32) -> i32 {
    match args.get(index) {
        Some(Datum::Int4(value)) => *value,
        _ => default,
    }
}

/// Parses an optional match number, defaulting to 1.
fn nth_arg(args: &[Datum], index: usize) -> i32 {
    int_arg(args, index, 1)
}

/// Converts a 1-based character position to a byte offset.
fn start_offset(text: &str, start: i32) -> usize {
    if start <= 1 {
        return 0;
    }
    let skip = usize::try_from(start - 1).unwrap_or(usize::MAX);
    text.char_indices()
        .nth(skip)
        .map_or(text.len(), |(offset, _)| offset)
}

/// Converts a byte offset to a 1-based character position.
fn char_position(text: &str, offset: usize) -> i32 {
    i32::try_from(text[..offset].chars().count() + 1).unwrap_or(i32::MAX)
}

/// Counts regular-expression matches.
fn count_with(
    text: &str,
    pattern: &str,
    start: i32,
    flags: RegexFlags,
) -> Result<Datum, FuncError> {
    validate_start(start)?;
    let offset = start_offset(text, start);
    let regex = compile(pattern, flags.ignore_case)?;
    let count = regex.find_iter(&text[offset..]).count();
    i32::try_from(count)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `regexp_count(text, pattern)`.
fn regexp_count(args: &[Datum]) -> Result<Datum, FuncError> {
    count_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        1,
        RegexFlags::default(),
    )
}

/// `regexp_count(text, pattern, flags)`.
fn regexp_count_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    count_with(text_arg(args, 0)?, text_arg(args, 1)?, 1, flags)
}

/// `regexp_count(text, pattern, flags, start)`.
fn regexp_count_flags_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = flags_arg(args, 2)?;
    let start = start_arg(args, 3);
    count_with(text_arg(args, 0)?, text_arg(args, 1)?, start, flags)
}

/// `regexp_count(text, pattern, start)`.
fn regexp_count_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    count_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        RegexFlags::default(),
    )
}

/// `regexp_count(text, pattern, start, flags)`.
fn regexp_count_start_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let flags = flags_arg(args, 3)?;
    count_with(text_arg(args, 0)?, text_arg(args, 1)?, start, flags)
}

/// Finds the position of a regular-expression match.
#[allow(clippy::too_many_arguments)]
fn instr_with(
    text: &str,
    pattern: &str,
    start: i32,
    nth: i32,
    endoption: i32,
    flags: RegexFlags,
    subexpr: i32,
) -> Result<Datum, FuncError> {
    validate_start(start)?;
    validate_nth_positive(nth)?;
    if endoption != 0 && endoption != 1 {
        return Err(FuncError::InvalidArgument(format!(
            "invalid value for parameter \"endoption\": {endoption}"
        )));
    }
    if subexpr < 0 {
        return Err(FuncError::InvalidArgument(format!(
            "invalid value for parameter \"subexpr\": {subexpr}"
        )));
    }
    let offset = start_offset(text, start);
    let regex = compile(pattern, flags.ignore_case)?;
    let slice = &text[offset..];
    let Some(found) = regex.find_iter(slice).nth(nth as usize - 1) else {
        return Ok(Datum::Int4(0));
    };
    if subexpr == 0 {
        let absolute = offset + if endoption == 1 { found.end } else { found.start };
        return Ok(Datum::Int4(char_position(text, absolute)));
    }
    let Some(captures) = regex.captures_iter(slice).nth(nth as usize - 1) else {
        return Ok(Datum::Int4(0));
    };
    let Some(group) = captures.get(subexpr as usize) else {
        return Ok(Datum::Int4(0));
    };
    let match_text = found.as_str(slice);
    let group_offset = match_text.find(group).unwrap_or(0);
    let absolute = offset
        + found.start
        + group_offset
        + if endoption == 1 { group.len() } else { 0 };
    Ok(Datum::Int4(char_position(text, absolute)))
}

/// `regexp_instr(text, pattern)`.
fn regexp_instr(args: &[Datum]) -> Result<Datum, FuncError> {
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        1,
        1,
        0,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_instr(text, pattern, flags)`.
fn regexp_instr_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        1,
        1,
        0,
        flags,
        0,
    )
}

/// `regexp_instr(text, pattern, flags, start)`.
fn regexp_instr_flags_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = flags_arg(args, 2)?;
    let start = start_arg(args, 3);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        1,
        0,
        flags,
        0,
    )
}

/// `regexp_instr(text, pattern, flags, start, n)`.
fn regexp_instr_flags_nth(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = flags_arg(args, 2)?;
    let start = start_arg(args, 3);
    let nth = nth_arg(args, 4);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        0,
        flags,
        0,
    )
}

/// `regexp_instr(text, pattern, start)`.
fn regexp_instr_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        1,
        0,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_instr(text, pattern, start, n)`.
fn regexp_instr_start_nth(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        0,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_instr(text, pattern, start, n, endoption)`.
fn regexp_instr_start_nth_endoption(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    let endoption = int_arg(args, 4, 0);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        endoption,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_instr(text, pattern, start, n, endoption, flags)`.
fn regexp_instr_start_nth_endoption_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    let endoption = int_arg(args, 4, 0);
    let flags = flags_arg(args, 5)?;
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        endoption,
        flags,
        0,
    )
}

/// `regexp_instr(text, pattern, start, n, endoption, flags, subexpr)`.
fn regexp_instr_start_nth_endoption_flags_subexpr(
    args: &[Datum],
) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    let endoption = int_arg(args, 4, 0);
    let flags = flags_arg(args, 5)?;
    let subexpr = int_arg(args, 6, 0);
    instr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        endoption,
        flags,
        subexpr,
    )
}

/// Returns the matching substring of a regular expression.
fn substr_with(
    text: &str,
    pattern: &str,
    start: i32,
    nth: i32,
    flags: RegexFlags,
    subexpr: i32,
) -> Result<Datum, FuncError> {
    validate_start(start)?;
    validate_nth_positive(nth)?;
    if subexpr < 0 {
        return Err(FuncError::InvalidArgument(format!(
            "invalid value for parameter \"subexpr\": {subexpr}"
        )));
    }
    let offset = start_offset(text, start);
    let regex = compile(pattern, flags.ignore_case)?;
    let slice = &text[offset..];
    if subexpr == 0 {
        Ok(match regex.find_iter(slice).nth(nth as usize - 1) {
            Some(found) => Datum::Text(found.as_str(slice).to_owned()),
            None => Datum::Null,
        })
    } else {
        Ok(match regex.captures_iter(slice).nth(nth as usize - 1) {
            Some(captures) => captures.get(subexpr as usize).map_or(Datum::Null, |group| {
                Datum::Text(group.to_owned())
            }),
            None => Datum::Null,
        })
    }
}

/// `regexp_substr(text, pattern)`.
fn regexp_substr(args: &[Datum]) -> Result<Datum, FuncError> {
    substr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        1,
        1,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_substr(text, pattern, flags)`.
fn regexp_substr_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = parse_flags(text_arg(args, 2)?)?;
    substr_with(text_arg(args, 0)?, text_arg(args, 1)?, 1, 1, flags, 0)
}

/// `regexp_substr(text, pattern, flags, start)`.
fn regexp_substr_flags_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let flags = flags_arg(args, 2)?;
    let start = start_arg(args, 3);
    substr_with(text_arg(args, 0)?, text_arg(args, 1)?, start, 1, flags, 0)
}

/// `regexp_substr(text, pattern, start)`.
fn regexp_substr_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    substr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        1,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_substr(text, pattern, start, n)`.
fn regexp_substr_start_nth(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    substr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        RegexFlags::default(),
        0,
    )
}

/// `regexp_substr(text, pattern, start, n, flags)`.
fn regexp_substr_start_nth_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    let flags = flags_arg(args, 4)?;
    substr_with(text_arg(args, 0)?, text_arg(args, 1)?, start, nth, flags, 0)
}

/// `regexp_substr(text, pattern, start, n, flags, subexpr)`.
fn regexp_substr_start_nth_flags_subexpr(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = start_arg(args, 2);
    let nth = nth_arg(args, 3);
    let flags = flags_arg(args, 4)?;
    let subexpr = int_arg(args, 5, 0);
    substr_with(
        text_arg(args, 0)?,
        text_arg(args, 1)?,
        start,
        nth,
        flags,
        subexpr,
    )
}

/// Tests whether a pattern matches.
fn like_impl_regex(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = text_arg(args, 0)?;
    let pattern = text_arg(args, 1)?;
    let flags = flags_arg(args, 2)?;
    let regex = compile(pattern, flags.ignore_case)?;
    Ok(Datum::Bool(regex.is_match(text)))
}

/// `regexp_like(text, pattern)`.
fn regexp_like(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl_regex(args)
}

/// `regexp_like(text, pattern, flags)`.
fn regexp_like_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    like_impl_regex(args)
}
