//! Money functions and arithmetic.

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_MONEY, OID_NUMERIC,
    OID_TEXT,
};

use crate::error::FuncError;
use crate::numeric_ops;
use crate::registry::{Registry, scalar};

/// Registers money arithmetic, comparisons and the `cash_words` stub.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(registry, "money", &[OID_NUMERIC], OID_MONEY, true, numeric_to_money)?;
    scalar(registry, "money", &[OID_INT4], OID_MONEY, true, int4_to_money)?;
    scalar(registry, "money", &[OID_INT8], OID_MONEY, true, int8_to_money)?;
    let money_pair = &[OID_MONEY, OID_MONEY];
    scalar(
        registry,
        "cash_cmp",
        money_pair,
        OID_INT4,
        true,
        crate::compare::cmp,
    )?;
    let money_int = &[OID_MONEY, OID_INT4];
    let money_numeric = &[OID_MONEY, OID_NUMERIC];
    let money_float = &[OID_MONEY, OID_FLOAT8];
    let money_float4 = &[OID_MONEY, OID_FLOAT4];
    let float4_money = &[OID_FLOAT4, OID_MONEY];
    let float8_money = &[OID_FLOAT8, OID_MONEY];

    for name in ["cash_pl", "+"] {
        scalar(registry, name, money_pair, OID_MONEY, true, money_add)?;
    }
    for name in ["cash_mi", "-"] {
        scalar(registry, name, money_pair, OID_MONEY, true, money_sub)?;
    }
    for name in ["cash_mul_int4", "*"] {
        scalar(registry, name, money_int, OID_MONEY, true, money_mul_int)?;
    }
    for name in ["cash_div_int4", "/"] {
        scalar(registry, name, money_int, OID_MONEY, true, money_div_int)?;
    }
    for name in ["cash_mul_numeric", "*"] {
        scalar(
            registry,
            name,
            money_numeric,
            OID_MONEY,
            true,
            money_mul_numeric,
        )?;
    }
    for name in ["cash_div_numeric", "/"] {
        scalar(
            registry,
            name,
            money_numeric,
            OID_MONEY,
            true,
            money_div_numeric,
        )?;
    }
    for name in ["cash_mul_flt8", "*"] {
        scalar(
            registry,
            name,
            money_float,
            OID_MONEY,
            true,
            money_mul_float,
        )?;
    }
    for name in ["cash_div_flt8", "/"] {
        scalar(
            registry,
            name,
            money_float,
            OID_MONEY,
            true,
            money_div_float,
        )?;
    }
    scalar(
        registry,
        "int2_mul_cash",
        &[OID_INT2, OID_MONEY],
        OID_MONEY,
        true,
        int2_mul_money,
    )?;
    scalar(
        registry,
        "int4_mul_cash",
        &[OID_INT4, OID_MONEY],
        OID_MONEY,
        true,
        int4_mul_money,
    )?;
    scalar(
        registry,
        "int8_mul_cash",
        &[OID_INT8, OID_MONEY],
        OID_MONEY,
        true,
        int8_mul_money,
    )?;
    scalar(
        registry,
        "cash_mul_flt4",
        money_float4,
        OID_MONEY,
        true,
        money_mul_float4,
    )?;
    scalar(
        registry,
        "flt4_mul_cash",
        float4_money,
        OID_MONEY,
        true,
        float4_mul_money,
    )?;
    scalar(
        registry,
        "flt8_mul_cash",
        float8_money,
        OID_MONEY,
        true,
        float8_mul_money,
    )?;
    scalar(
        registry,
        "cash_mul_int2",
        &[OID_MONEY, OID_INT2],
        OID_MONEY,
        true,
        cash_mul_int2,
    )?;
    scalar(
        registry,
        "cash_mul_int8",
        &[OID_MONEY, OID_INT8],
        OID_MONEY,
        true,
        cash_mul_int8,
    )?;
    scalar(
        registry,
        "cash_div_int2",
        &[OID_MONEY, OID_INT2],
        OID_MONEY,
        true,
        cash_div_int2,
    )?;
    scalar(
        registry,
        "cash_div_int8",
        &[OID_MONEY, OID_INT8],
        OID_MONEY,
        true,
        cash_div_int8,
    )?;
    scalar(
        registry,
        "cash_div_cash",
        money_pair,
        OID_FLOAT8,
        true,
        cash_div_cash,
    )?;
    scalar(
        registry,
        "cash_div_flt4",
        money_float4,
        OID_MONEY,
        true,
        money_div_float4,
    )?;
    scalar(
        registry,
        "cashlarger",
        money_pair,
        OID_MONEY,
        true,
        cash_larger,
    )?;
    scalar(
        registry,
        "cashsmaller",
        money_pair,
        OID_MONEY,
        true,
        cash_smaller,
    )?;

    for (name, function) in [
        ("cash_eq", money_eq as crate::function::ScalarFn),
        ("=", money_eq),
        ("cash_ne", money_ne),
        ("<>", money_ne),
        ("cash_lt", money_lt),
        ("<", money_lt),
        ("cash_le", money_le),
        ("<=", money_le),
        ("cash_gt", money_gt),
        (">", money_gt),
        ("cash_ge", money_ge),
        (">=", money_ge),
    ] {
        registry.register_builtin(
            name,
            money_pair,
            OID_BOOL,
            crate::function::FunctionKind::Scalar,
            crate::function::Volatility::Immutable,
            true,
            crate::function::Implementation::Scalar(function),
        )?;
    }
    scalar(
        registry,
        "cash_words",
        &[OID_MONEY],
        OID_TEXT,
        true,
        cash_words,
    )?;
    Ok(())
}

/// Extracts a money argument.
fn money_arg(args: &[Datum], index: usize) -> Result<Money, FuncError> {
    match args.get(index) {
        Some(Datum::Money(value)) => Ok(*value),
        other => Err(wrong_type("money", other)),
    }
}

/// Extracts an `int2` argument.
fn int2_arg(args: &[Datum], index: usize) -> Result<i16, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(*value),
        other => Err(wrong_type("smallint", other)),
    }
}

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an `int8` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts a numeric argument, accepting integers and floats too.
fn numeric_arg(args: &[Datum], index: usize) -> Result<Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value.clone()),
        Some(Datum::Int2(value)) => Ok(Numeric::from_i64(i64::from(*value))),
        Some(Datum::Int4(value)) => Ok(Numeric::from_i64(i64::from(*value))),
        Some(Datum::Int8(value)) => Ok(Numeric::from_i64(*value)),
        Some(Datum::Float4(value)) => Numeric::parse(&value.to_string())
            .map_err(|error| FuncError::InvalidArgument(error.to_string())),
        Some(Datum::Float8(value)) => Numeric::parse(&value.to_string())
            .map_err(|error| FuncError::InvalidArgument(error.to_string())),
        other => Err(wrong_type("numeric", other)),
    }
}

/// Extracts a `float8` argument.
fn float_arg(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(value)) => Ok(*value),
        Some(Datum::Float4(value)) => Ok(f64::from(*value)),
        Some(Datum::Int4(value)) => Ok(f64::from(*value)),
        other => Err(wrong_type("double precision", other)),
    }
}

/// `money(numeric)`.
fn numeric_to_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    Ok(Datum::Money(Money::from_numeric(&value).map_err(
        |e| match e {
            TypeError::NumericOverflow => FuncError::OutOfRange("money out of range".into()),
            other => FuncError::InvalidArgument(other.to_string()),
        },
    )?))
}

/// `money(int4)`.
fn int4_to_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = int_arg(args, 0)? as i64;
    let cents = value
        .checked_mul(100)
        .ok_or(FuncError::OutOfRange("money out of range".into()))?;
    Ok(Datum::Money(Money::from_cents(cents)))
}

/// `money(int8)`.
fn int8_to_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = int8_arg(args, 0)?;
    let cents = value
        .checked_mul(100)
        .ok_or(FuncError::OutOfRange("money out of range".into()))?;
    Ok(Datum::Money(Money::from_cents(cents)))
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

/// Maps a value error to a function error.
fn money_error(error: TypeError) -> FuncError {
    match error {
        TypeError::NumericOverflow => FuncError::OutOfRange("money out of range".into()),
        other => FuncError::InvalidArgument(other.to_string()),
    }
}

/// `money + money`.
fn money_add(args: &[Datum]) -> Result<Datum, FuncError> {
    money_arg(args, 0)?
        .checked_add(money_arg(args, 1)?)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money - money`.
fn money_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    money_arg(args, 0)?
        .checked_sub(money_arg(args, 1)?)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money * integer`.
fn money_mul_int(args: &[Datum]) -> Result<Datum, FuncError> {
    money_arg(args, 0)?
        .checked_mul(i64::from(int_arg(args, 1)?))
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money * smallint`.
fn cash_mul_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    money_arg(args, 0)?
        .checked_mul(i64::from(int2_arg(args, 1)?))
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money * bigint`.
fn cash_mul_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    money_arg(args, 0)?
        .checked_mul(int8_arg(args, 1)?)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money / smallint`, truncating toward zero like PostgreSQL.
fn cash_div_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = i64::from(int2_arg(args, 1)?);
    divide_money_int(value, divisor)
}

/// `money / bigint`, truncating toward zero like PostgreSQL.
fn cash_div_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = int8_arg(args, 1)?;
    divide_money_int(value, divisor)
}

/// Truncating integer division of a money value by an integer.
fn divide_money_int(value: Money, divisor: i64) -> Result<Datum, FuncError> {
    if divisor == 0 {
        return Err(FuncError::DivisionByZero);
    }
    value
        .cents()
        .checked_div(divisor)
        .map(|cents| Datum::Money(Money::from_cents(cents)))
        .ok_or_else(|| FuncError::OutOfRange("money out of range".into()))
}

/// `cash_div_cash(money, money)`: ratio of two money values as `float8`.
fn cash_div_cash(args: &[Datum]) -> Result<Datum, FuncError> {
    let dividend = money_arg(args, 0)?;
    let divisor = money_arg(args, 1)?;
    if divisor.cents() == 0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Float8(
        dividend.cents() as f64 / divisor.cents() as f64,
    ))
}

/// `int2 * cash`.
fn int2_mul_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = i64::from(int2_arg(args, 0)?);
    money_arg(args, 1)?
        .checked_mul(factor)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `int4 * cash`.
fn int4_mul_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = i64::from(int_arg(args, 0)?);
    money_arg(args, 1)?
        .checked_mul(factor)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `int8 * cash`.
fn int8_mul_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = int8_arg(args, 0)?;
    money_arg(args, 1)?
        .checked_mul(factor)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money / integer`, rounding to cents.
fn money_div_int(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = int_arg(args, 1)?;
    if divisor == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let divisor = Numeric::from_i64(i64::from(divisor));
    divide_money(value, &divisor)
}

/// `money * numeric`.
fn money_mul_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let factor = numeric_arg(args, 1)?;
    let product = value
        .to_numeric()
        .checked_mul(&factor)
        .map_err(money_error)?;
    Money::from_numeric(&product)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money / numeric`, rounding to cents.
fn money_div_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = numeric_arg(args, 1)?;
    divide_money(value, &divisor)
}

/// Divides money by a numeric, rounding to cents.
fn divide_money(value: Money, divisor: &Numeric) -> Result<Datum, FuncError> {
    let quotient = numeric_ops::divide(&value.to_numeric(), divisor, 2)?;
    Money::from_numeric(&quotient)
        .map(Datum::Money)
        .map_err(money_error)
}

/// `money * double precision`.
fn money_mul_float(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let factor = float_arg(args, 1)?;
    scale_money(value, factor)
}

/// Extracts a `float4` argument.
fn float4_arg(args: &[Datum], index: usize) -> Result<f32, FuncError> {
    match args.get(index) {
        Some(Datum::Float4(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(*value as f32),
        other => Err(wrong_type("real", other)),
    }
}

/// `cash * real`.
fn money_mul_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let factor = f64::from(float4_arg(args, 1)?);
    scale_money(value, factor)
}

/// `cash / real`, rounding to cents like PostgreSQL's `cash_div_flt4`.
fn money_div_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = f64::from(float4_arg(args, 1)?);
    if divisor == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    let quotient = value.cents() as f64 / divisor;
    if !quotient.is_finite() {
        return Err(FuncError::OutOfRange("money out of range".into()));
    }
    let rounded = quotient.round_ties_even();
    if rounded < i64::MIN as f64 || rounded > i64::MAX as f64 {
        return Err(FuncError::OutOfRange("money out of range".into()));
    }
    Ok(Datum::Money(Money::from_cents(rounded as i64)))
}

/// `real * cash`.
fn float4_mul_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = f64::from(float4_arg(args, 0)?);
    let value = money_arg(args, 1)?;
    scale_money(value, factor)
}

/// `double precision * cash`.
fn float8_mul_money(args: &[Datum]) -> Result<Datum, FuncError> {
    let factor = float_arg(args, 0)?;
    let value = money_arg(args, 1)?;
    scale_money(value, factor)
}

/// `cashlarger(money, money)`.
fn cash_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = money_arg(args, 0)?;
    let right = money_arg(args, 1)?;
    Ok(Datum::Money(left.max(right)))
}

/// `cashsmaller(money, money)`.
fn cash_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = money_arg(args, 0)?;
    let right = money_arg(args, 1)?;
    Ok(Datum::Money(left.min(right)))
}

/// `money / double precision`.
fn money_div_float(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = money_arg(args, 0)?;
    let divisor = float_arg(args, 1)?;
    if divisor == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    scale_money(value, 1.0 / divisor)
}

/// Multiplies the cents of a money value by a float, rounding like
/// PostgreSQL's `rint` (round half to even).
fn scale_money(value: Money, factor: f64) -> Result<Datum, FuncError> {
    let scaled = value.cents() as f64 * factor;
    if !scaled.is_finite() {
        return Err(FuncError::OutOfRange("money out of range".into()));
    }
    let rounded = scaled.round_ties_even();
    if rounded < i64::MIN as f64 || rounded > i64::MAX as f64 {
        return Err(FuncError::OutOfRange("money out of range".into()));
    }
    Ok(Datum::Money(Money::from_cents(rounded as i64)))
}

/// Defines one boolean money comparison.
macro_rules! money_compare {
    ($name:ident, $body:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = money_arg(args, 0)?;
            let right = money_arg(args, 1)?;
            let predicate: fn(&Money, &Money) -> bool = $body;
            Ok(Datum::Bool(predicate(&left, &right)))
        }
    };
}

money_compare!(money_eq, |left, right| left == right);
money_compare!(money_ne, |left, right| left != right);
money_compare!(money_lt, |left, right| left < right);
money_compare!(money_le, |left, right| left <= right);
money_compare!(money_gt, |left, right| left > right);
money_compare!(money_ge, |left, right| left >= right);

/// `cash_words(money)`: recognized but not implemented.
fn cash_words(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("cash_words is not supported".into()))
}
