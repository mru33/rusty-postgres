//! Bit-string (`bit` and `varbit`) functions and operators.

use std::cmp::Ordering;

use rusty_types::bitstring::BitString;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BIT, OID_BOOL, OID_INT4, OID_INT8, OID_VARBIT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers bit-string functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    macro_rules! register_family {
        ($oid:expr) => {{
            scalar(registry, "bit_length", &[$oid], OID_INT4, true, bit_length)?;
            scalar(registry, "length", &[$oid], OID_INT4, true, bit_length)?;
            scalar(
                registry,
                "octet_length",
                &[$oid],
                OID_INT4,
                true,
                octet_length,
            )?;
            scalar(registry, "bit_count", &[$oid], OID_INT8, true, bit_count)?;
            scalar(
                registry,
                "get_bit",
                &[$oid, OID_INT4],
                OID_INT4,
                true,
                get_bit,
            )?;
            scalar(
                registry,
                "set_bit",
                &[$oid, OID_INT4, OID_INT4],
                $oid,
                true,
                set_bit,
            )?;
            scalar(
                registry,
                "substring",
                &[$oid, OID_INT4],
                $oid,
                true,
                substring,
            )?;
            scalar(
                registry,
                "substring",
                &[$oid, OID_INT4, OID_INT4],
                $oid,
                true,
                substring_length,
            )?;
            scalar(registry, "substr", &[$oid, OID_INT4], $oid, true, substring)?;
            scalar(
                registry,
                "substr",
                &[$oid, OID_INT4, OID_INT4],
                $oid,
                true,
                substring_length,
            )?;
            scalar(
                registry,
                "position",
                &[$oid, $oid],
                OID_INT4,
                true,
                position,
            )?;
            scalar(
                registry,
                "overlay",
                &[$oid, $oid, OID_INT4],
                $oid,
                true,
                overlay,
            )?;
            scalar(
                registry,
                "overlay",
                &[$oid, $oid, OID_INT4, OID_INT4],
                $oid,
                true,
                overlay_length,
            )?;
            scalar(registry, "&", &[$oid, $oid], $oid, true, bitand)?;
            scalar(registry, "|", &[$oid, $oid], $oid, true, bitor)?;
            scalar(registry, "#", &[$oid, $oid], $oid, true, bitxor)?;
            scalar(registry, "~", &[$oid], $oid, true, bitnot)?;
            scalar(registry, "<<", &[$oid, OID_INT4], $oid, true, shift_left)?;
            scalar(registry, ">>", &[$oid, OID_INT4], $oid, true, shift_right)?;
            scalar(registry, "||", &[$oid, $oid], OID_VARBIT, true, concat)?;
            for (symbol, function) in [
                ("=", bit_eq as fn(&[Datum]) -> Result<Datum, FuncError>),
                ("<>", bit_ne),
                ("<", bit_lt),
                ("<=", bit_le),
                (">", bit_gt),
                (">=", bit_ge),
            ] {
                scalar(registry, symbol, &[$oid, $oid], OID_BOOL, true, function)?;
            }
        }};
    }
    register_family!(OID_BIT);
    register_family!(OID_VARBIT);

    for (name, function) in [
        ("biteq", bit_eq as crate::function::ScalarFn),
        ("bitne", bit_ne),
        ("bitlt", bit_lt),
        ("bitle", bit_le),
        ("bitgt", bit_gt),
        ("bitge", bit_ge),
    ] {
        scalar(
            registry,
            name,
            &[OID_BIT, OID_BIT],
            OID_BOOL,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "bitcmp",
        &[OID_BIT, OID_BIT],
        OID_INT4,
        true,
        bit_cmp,
    )?;
    for (name, function) in [
        ("varbiteq", bit_eq as crate::function::ScalarFn),
        ("varbitne", bit_ne),
        ("varbitlt", bit_lt),
        ("varbitle", bit_le),
        ("varbitgt", bit_gt),
        ("varbitge", bit_ge),
    ] {
        scalar(
            registry,
            name,
            &[OID_VARBIT, OID_VARBIT],
            OID_BOOL,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "varbitcmp",
        &[OID_VARBIT, OID_VARBIT],
        OID_INT4,
        true,
        bit_cmp,
    )?;
    scalar(
        registry,
        "bit",
        &[OID_INT4, OID_INT4],
        OID_BIT,
        true,
        bit_from_int4,
    )?;
    scalar(
        registry,
        "bit",
        &[OID_INT8, OID_INT4],
        OID_BIT,
        true,
        bit_from_int8,
    )?;
    scalar(
        registry,
        "bit",
        &[OID_BIT, OID_INT4, OID_BOOL],
        OID_BIT,
        true,
        bit_resize,
    )?;
    scalar(
        registry,
        "varbit",
        &[OID_VARBIT, OID_INT4, OID_BOOL],
        OID_VARBIT,
        true,
        varbit_resize,
    )?;

    // Public named entry points.
    for (name, function) in [
        ("bitand", bitand as fn(&[Datum]) -> Result<Datum, FuncError>),
        ("bitor", bitor),
        ("bitxor", bitxor),
    ] {
        scalar(registry, name, &[OID_BIT, OID_BIT], OID_BIT, true, function)?;
        scalar(
            registry,
            name,
            &[OID_VARBIT, OID_VARBIT],
            OID_VARBIT,
            true,
            function,
        )?;
    }
    scalar(registry, "bitnot", &[OID_BIT], OID_BIT, true, bitnot)?;
    scalar(registry, "bitnot", &[OID_VARBIT], OID_VARBIT, true, bitnot)?;
    scalar(
        registry,
        "bitshiftleft",
        &[OID_BIT, OID_INT4],
        OID_BIT,
        true,
        shift_left,
    )?;
    scalar(
        registry,
        "bitshiftleft",
        &[OID_VARBIT, OID_INT4],
        OID_VARBIT,
        true,
        shift_left,
    )?;
    scalar(
        registry,
        "bitshiftright",
        &[OID_BIT, OID_INT4],
        OID_BIT,
        true,
        shift_right,
    )?;
    scalar(
        registry,
        "bitshiftright",
        &[OID_VARBIT, OID_INT4],
        OID_VARBIT,
        true,
        shift_right,
    )?;
    scalar(
        registry,
        "bitcat",
        &[OID_VARBIT, OID_VARBIT],
        OID_VARBIT,
        true,
        concat,
    )?;
    scalar(registry, "int4", &[OID_BIT], OID_INT4, true, int4)?;
    scalar(registry, "int8", &[OID_BIT], OID_INT8, true, int8)?;
    Ok(())
}

/// Extracts a bit string argument.
fn bits_arg(args: &[Datum], index: usize) -> Result<BitString, FuncError> {
    match args.get(index) {
        Some(Datum::Bit(value)) | Some(Datum::VarBit(value)) => Ok(value.clone()),
        other => Err(wrong_type("bit", other)),
    }
}

/// Extracts an integer argument.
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

/// Rebuilds a bit-string result with the same variant as `template`.
fn same_variant(template: &Datum, value: BitString) -> Datum {
    match template {
        Datum::VarBit(_) => Datum::VarBit(value),
        _ => Datum::Bit(value),
    }
}

/// `bit_length(bit)` and `length(bit)`.
fn bit_length(args: &[Datum]) -> Result<Datum, FuncError> {
    i32::try_from(bits_arg(args, 0)?.length())
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `octet_length(bit)`.
fn octet_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let length = bits_arg(args, 0)?.length().div_ceil(8);
    i32::try_from(length)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `bit_count(bit)`.
fn bit_count(args: &[Datum]) -> Result<Datum, FuncError> {
    i64::try_from(bits_arg(args, 0)?.bit_count())
        .map(Datum::Int8)
        .map_err(|_| FuncError::Overflow)
}

fn bit_index_error(index: i32, length: usize) -> FuncError {
    FuncError::Runtime {
        sqlstate: "2202E",
        message: format!("bit index {index} out of valid range (0..{})", length as i64 - 1),
    }
}

/// `get_bit(bit, integer)`.
fn get_bit(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let index = int_arg(args, 1)?;
    let value = bits
        .get_bit(index)
        .map_err(|_| bit_index_error(index, bits.length()))?;
    Ok(Datum::Int4(i32::from(value)))
}

/// `set_bit(bit, integer, integer)`.
fn set_bit(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut bits = bits_arg(args, 0)?;
    let index = int_arg(args, 1)?;
    let raw_value = int_arg(args, 2)?;
    bits.get_bit(index)
        .map_err(|_| bit_index_error(index, bits.length()))?;
    if raw_value != 0 && raw_value != 1 {
        return Err(FuncError::InvalidArgument("new bit must be 0 or 1".to_owned()));
    }
    bits.set_bit(index, raw_value != 0)
        .map_err(|_| bit_index_error(index, bits.length()))?;
    Ok(same_variant(&args[0], bits))
}

/// `substring(bit, integer)`.
fn substring(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let start = int_arg(args, 1)?;
    Ok(same_variant(&args[0], bits.substring(start, None)))
}

/// `substring(bit, integer, integer)`.
fn substring_length(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let start = int_arg(args, 1)?;
    let length = int_arg(args, 2)?;
    if length < 0 {
        return Err(FuncError::Runtime {
            sqlstate: "22011",
            message: "negative substring length not allowed".into(),
        });
    }
    Ok(same_variant(&args[0], bits.substring(start, Some(length))))
}

/// `position(bit IN bit)`.
fn position(args: &[Datum]) -> Result<Datum, FuncError> {
    let needle = bits_arg(args, 0)?;
    let haystack = bits_arg(args, 1)?;
    i32::try_from(haystack.position(&needle))
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// Replaces a span of a bit string.
///
/// Mirrors PostgreSQL's `bit_overlay`: a non-positive start is a substring
/// error, `start + length` must fit an `int4`, and a negative length only
/// moves the suffix start backwards.
fn overlay_impl(args: &[Datum], length: Option<i32>) -> Result<Datum, FuncError> {
    let source = bits_arg(args, 0)?;
    let replacement = bits_arg(args, 1)?;
    let start = int_arg(args, 2)?;
    if start <= 0 {
        return Err(FuncError::Runtime {
            sqlstate: "22011",
            message: "negative substring length not allowed".into(),
        });
    }
    let source_text = source.to_string();
    let replacement_text = replacement.to_string();
    let source_chars: Vec<char> = source_text.chars().collect();
    let replacement_len = replacement_text.chars().count() as i64;
    let count = length.map(i64::from).unwrap_or(replacement_len);
    let suffix_start = i64::from(start)
        .checked_add(count)
        .filter(|value| *value >= i64::from(i32::MIN) && *value <= i64::from(i32::MAX))
        .ok_or_else(|| FuncError::Runtime {
            sqlstate: "22003",
            message: "integer out of range".into(),
        })?;
    let prefix_len = usize::try_from(start - 1)
        .unwrap_or(usize::MAX)
        .min(source_chars.len());
    let suffix_skip = if suffix_start > 1 {
        usize::try_from(suffix_start - 1).unwrap_or(usize::MAX)
    } else {
        0
    }
    .min(source_chars.len());
    let mut result = String::new();
    result.extend(&source_chars[..prefix_len]);
    result.push_str(&replacement_text);
    result.extend(&source_chars[suffix_skip..]);
    let bits = BitString::parse(&result)
        .map_err(|_| FuncError::InvalidArgument("invalid bit string result from overlay".into()))?;
    Ok(same_variant(&args[0], bits))
}

/// `overlay(bit, bit, integer)`.
fn overlay(args: &[Datum]) -> Result<Datum, FuncError> {
    overlay_impl(args, None)
}

/// `overlay(bit, bit, integer, integer)`.
fn overlay_length(args: &[Datum]) -> Result<Datum, FuncError> {
    overlay_impl(args, Some(int_arg(args, 3)?))
}

/// `bit & bit`.
fn bitand(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bits_arg(args, 0)?;
    let right = bits_arg(args, 1)?;
    left.and(&right)
        .map(|value| same_variant(&args[0], value))
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `bit | bit`.
fn bitor(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bits_arg(args, 0)?;
    let right = bits_arg(args, 1)?;
    left.or(&right)
        .map(|value| same_variant(&args[0], value))
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `bit # bit`.
fn bitxor(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bits_arg(args, 0)?;
    let right = bits_arg(args, 1)?;
    left.xor(&right)
        .map(|value| same_variant(&args[0], value))
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `~ bit`.
fn bitnot(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    Ok(same_variant(&args[0], bits.not()))
}

/// `bit << integer`.
fn shift_left(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let count = int_arg(args, 1)?;
    Ok(same_variant(&args[0], bits.shift_left(count)))
}

/// `bit >> integer`.
fn shift_right(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let count = int_arg(args, 1)?;
    Ok(same_variant(&args[0], bits.shift_right(count)))
}

/// `bit || bit`: concatenation returns `varbit`.
fn concat(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bits_arg(args, 0)?;
    let right = bits_arg(args, 1)?;
    Ok(Datum::VarBit(left.concat(&right)))
}

/// Macro for bit-string comparison operators.
macro_rules! bit_compare {
    ($name:ident, $predicate:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = bits_arg(args, 0)?;
            let right = bits_arg(args, 1)?;
            let predicate: fn(std::cmp::Ordering) -> bool = $predicate;
            Ok(Datum::Bool(predicate(left.cmp(&right))))
        }
    };
}

bit_compare!(bit_eq, Ordering::is_eq);
bit_compare!(bit_ne, Ordering::is_ne);
bit_compare!(bit_lt, Ordering::is_lt);
bit_compare!(bit_le, Ordering::is_le);
bit_compare!(bit_gt, Ordering::is_gt);
bit_compare!(bit_ge, Ordering::is_ge);

/// `bitcmp(bit, bit)` and `varbitcmp(varbit, varbit)`.
fn bit_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bits_arg(args, 0)?;
    let right = bits_arg(args, 1)?;
    Ok(Datum::Int4(match left.cmp(&right) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }))
}

/// Builds a fixed-width bit string from a signed integer, sign-filling bits
/// above the source width.
fn bit_from_integer(value: i64, width: i32) -> Result<Datum, FuncError> {
    let width = if width <= 0 { 1 } else { width };
    let width = usize::try_from(width).map_err(|_| FuncError::Overflow)?;
    if width > 1_000_000 {
        return Err(FuncError::OutOfRange(
            "bit string length exceeds the maximum allowed".into(),
        ));
    }
    let bits = if width <= 64 {
        BitString::from_i64(value, width as u32).map_err(|_| FuncError::Overflow)?
    } else {
        let mut bits = Vec::with_capacity(width);
        bits.extend(std::iter::repeat(value < 0).take(width - 64));
        for index in (0..64).rev() {
            bits.push((value as u64 >> index) & 1 == 1);
        }
        BitString::from_bits(&bits)
    };
    Ok(Datum::Bit(bits))
}

/// `bit(int4, int4)`.
fn bit_from_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::Int4(value)) => i64::from(*value),
        other => return Err(wrong_type("integer", other)),
    };
    bit_from_integer(value, int_arg(args, 1)?)
}

/// `bit(int8, int4)`.
fn bit_from_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::Int8(value)) => *value,
        other => return Err(wrong_type("bigint", other)),
    };
    bit_from_integer(value, int_arg(args, 1)?)
}

/// `bit(bit, int4, bool)`: resize a bit string.
fn bit_resize(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let length = int_arg(args, 1)?;
    let explicit = match args.get(2) {
        Some(Datum::Bool(value)) => *value,
        other => return Err(wrong_type("boolean", other)),
    };
    if length <= 0 || usize::try_from(length).ok() == Some(bits.length()) {
        return Ok(Datum::Bit(bits));
    }
    if !explicit {
        return Err(FuncError::InvalidArgument(format!(
            "bit string length {} does not match type bit({length})",
            bits.length()
        )));
    }
    let length = usize::try_from(length).map_err(|_| FuncError::Overflow)?;
    Ok(Datum::Bit(bits.resize(length)))
}

/// `varbit(varbit, int4, bool)`: typmod coercion for varbit.
fn varbit_resize(args: &[Datum]) -> Result<Datum, FuncError> {
    let bits = bits_arg(args, 0)?;
    let typmod = int_arg(args, 1)?;
    let _explicit = match args.get(2) {
        Some(Datum::Bool(value)) => *value,
        other => return Err(wrong_type("boolean", other)),
    };
    if typmod < 0 {
        return Ok(Datum::VarBit(bits));
    }
    let max_len = usize::try_from(typmod).map_err(|_| FuncError::Overflow)?;
    if bits.length() > max_len {
        return Err(FuncError::InvalidArgument(format!(
            "bit string too long for type bit varying({max_len})"
        )));
    }
    Ok(Datum::VarBit(bits))
}

/// `int4(bit)`.
fn int4(args: &[Datum]) -> Result<Datum, FuncError> {
    bits_arg(args, 0)?
        .to_i32()
        .map(Datum::Int4)
        .ok_or(FuncError::Overflow)
}

/// `int8(bit)`.
fn int8(args: &[Datum]) -> Result<Datum, FuncError> {
    bits_arg(args, 0)?
        .to_i64()
        .map(Datum::Int8)
        .ok_or(FuncError::Overflow)
}

#[cfg(test)]
mod tests {
    use rusty_types::bitstring::BitString;
    use rusty_types::datum::Datum;

    use super::{get_bit, set_bit};

    #[test]
    fn get_bit_out_of_range_uses_array_subscript_sqlstate() {
        let bits = Datum::VarBit(BitString::parse("1010").expect("valid"));
        let err = get_bit(&[bits, Datum::Int4(5)]).expect_err("out of range");
        assert_eq!(err.sqlstate(), "2202E");
        assert_eq!(err.to_string(), "bit index 5 out of valid range (0..3)");
    }

    #[test]
    fn set_bit_out_of_range_uses_array_subscript_sqlstate() {
        let bits = Datum::VarBit(BitString::parse("1010").expect("valid"));
        let err = set_bit(&[bits, Datum::Int4(-1), Datum::Int4(1)]).expect_err("out of range");
        assert_eq!(err.sqlstate(), "2202E");
        assert_eq!(err.to_string(), "bit index -1 out of valid range (0..3)");
    }

    #[test]
    fn set_bit_invalid_value_uses_invalid_parameter_sqlstate() {
        let bits = Datum::VarBit(BitString::parse("1010").expect("valid"));
        let err = set_bit(&[bits, Datum::Int4(0), Datum::Int4(2)]).expect_err("invalid value");
        assert_eq!(err.sqlstate(), "22023");
        assert_eq!(err.to_string(), "new bit must be 0 or 1");
    }

    #[test]
    fn set_bit_out_of_range_precedes_invalid_value() {
        let bits = Datum::VarBit(BitString::parse("1010").expect("valid"));
        let err = set_bit(&[bits, Datum::Int4(10), Datum::Int4(2)]).expect_err("out of range");
        assert_eq!(err.sqlstate(), "2202E");
        assert_eq!(err.to_string(), "bit index 10 out of valid range (0..3)");
    }
}
