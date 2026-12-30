//! Integration tests for arbitrary-precision numerics.

use rusty_types::datum::Datum;
use rusty_types::numeric::{Numeric, NumericSign};
use rusty_types::oid::OID_NUMERIC;
use rusty_types::typeio::TypeIo;

const A: &str = "1234567890123456789012345678901234567890";
const B: &str = "9876543210987654321098765432109876543210";
const A_PLUS_B: &str = "11111111101111111110111111111011111111100";
const A_MINUS_B: &str = "-8641975320864197532086419753208641975320";
const A_TIMES_B: &str =
    "12193263113702179522618503273386678859448712086533622923332237463801111263526900";
const X: &str = "1234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890";
const Y: &str = "9876543210987654321098765432109876543210987654321098765432109876543210987654321098765432109876543210";
const X_TIMES_Y: &str = "12193263113702179522618503273386678859451150739156363359236761164455788599298790108215200135650052123609205801112635258986434993786160646167367779295611949397448712086533622923332237463801111263526900";

fn num(text: &str) -> Numeric {
    text.parse().unwrap()
}

#[test]
fn parse_display_large_integers() {
    assert_eq!(num(A).to_string(), A);
    assert_eq!(num(B).to_string(), B);
    assert_eq!(num(&format!("-{A}")).to_string(), format!("-{A}"));
}

#[test]
fn parse_display_fractions_and_scale() {
    let value = num("123.4500");
    assert_eq!(value.to_string(), "123.4500");
    assert_eq!(value.dscale(), 4);
    assert_eq!(num("0.00001").to_string(), "0.00001");
    assert_eq!(num("1e10").to_string(), "10000000000");
    assert_eq!(num("1e-10").to_string(), "0.0000000001");
}

#[test]
fn parse_display_roundtrip() {
    for text in [
        "0",
        "0.00",
        "-0.00",
        "1",
        "-1",
        "123.45",
        "0.0001",
        "10000",
        "-999999.999",
        A,
        X,
        "1e10",
        "1e-10",
    ] {
        let value = num(text);
        assert_eq!(num(&value.to_string()), value, "roundtrip {text}");
    }
}

#[test]
fn negative_zero_normalizes() {
    let value = num("-0.00");
    assert_eq!(value.sign(), NumericSign::Positive);
    assert_eq!(value.to_string(), "0.00");
    assert!(value.is_zero());
}

#[test]
fn fast_path_accessors() {
    let value = num("1.500");
    assert_eq!(value.coefficient(), 1500);
    assert_eq!(value.scale(), 3);
    assert_eq!(value.to_i128(), Some(1500));
    let large = num(X);
    assert_eq!(large.to_i128(), None);
    assert_eq!(large.coefficient(), i128::MAX);
}

#[test]
fn from_digits_and_metadata() {
    let value = Numeric::from_digits(vec![1, 5000], 0, 1, NumericSign::Positive).unwrap();
    assert_eq!(value.to_string(), "1.5");
    assert_eq!(value.digits(), &[1, 5000]);
    assert_eq!(value.weight(), 0);
    assert_eq!(value.dscale(), 1);
    assert!(Numeric::from_digits(vec![10_000], 0, 0, NumericSign::Positive).is_err());
}

#[test]
fn new_compatibility_constructor() {
    assert_eq!(Numeric::new(42, 0).unwrap().to_string(), "42");
    assert_eq!(Numeric::new(-1500, 3).unwrap().to_string(), "-1.500");
    assert_eq!(Numeric::new(0, 2).unwrap().to_string(), "0.00");
    assert!(Numeric::new(1, -1).is_err());
}

#[test]
fn addition_of_40_digit_numbers() {
    assert_eq!(num(A).checked_add(&num(B)).unwrap().to_string(), A_PLUS_B);
}

#[test]
fn subtraction_of_40_digit_numbers() {
    assert_eq!(num(A).checked_sub(&num(B)).unwrap().to_string(), A_MINUS_B);
    assert_eq!(
        num(B).checked_sub(&num(A)).unwrap().to_string(),
        &A_MINUS_B[1..]
    );
}

#[test]
fn multiplication_of_40_digit_numbers() {
    assert_eq!(num(A).checked_mul(&num(B)).unwrap().to_string(), A_TIMES_B);
}

#[test]
fn multiplication_of_100_digit_numbers() {
    let product = num(X).checked_mul(&num(Y)).unwrap();
    assert_eq!(product.to_string(), X_TIMES_Y);
    assert_eq!(product.dscale(), 0);
}

#[test]
fn division_scale_rule() {
    let quotient = num("1").checked_div(&num("3")).unwrap();
    assert_eq!(quotient.dscale(), 20);
    assert_eq!(quotient.to_string(), "0.33333333333333333333");

    let quotient = num("2").checked_div(&num("7")).unwrap();
    assert_eq!(quotient.to_string(), "0.28571428571428571429");

    let quotient = num(A).checked_div(&num(B)).unwrap();
    assert_eq!(quotient.to_string(), "0.12499999886093750001");

    let quotient = num("123.45").checked_div(&num("0.5")).unwrap();
    assert_eq!(quotient.dscale(), 16);
    assert_eq!(quotient.to_string(), "246.9000000000000000");

    let quotient = num("10").checked_div(&num("2")).unwrap();
    assert_eq!(quotient.dscale(), 16);
    assert_eq!(quotient.to_string(), "5.0000000000000000");
}

#[test]
fn division_reverses_multiplication() {
    let product = num(A).checked_mul(&num(B)).unwrap();
    assert_eq!(product.checked_div(&num(B)).unwrap(), num(A));
}

#[test]
fn division_by_zero() {
    assert_eq!(
        num("1").checked_div(&num("0")),
        Err(rusty_types::TypeError::DivisionByZero)
    );
}

#[test]
fn modulo() {
    assert_eq!(num("7").checked_rem(&num("3")).unwrap(), num("1"));
    assert_eq!(num("-7").checked_rem(&num("3")).unwrap(), num("-1"));
    assert_eq!(num("7").checked_rem(&num("-3")).unwrap(), num("1"));
    assert_eq!(num("7.5").checked_rem(&num("2")).unwrap(), num("1.5"));
}

#[test]
fn rounding_half_away_from_zero() {
    assert_eq!(num("2.5").round(0).unwrap().to_string(), "3");
    assert_eq!(num("-2.5").round(0).unwrap().to_string(), "-3");
    assert_eq!(num("1.2345").round(2).unwrap().to_string(), "1.23");
    assert_eq!(num("1.2355").round(2).unwrap().to_string(), "1.24");
    assert_eq!(num("1.999").round(2).unwrap().to_string(), "2.00");
}

#[test]
fn truncation() {
    assert_eq!(num("123.456").trunc(2).unwrap().to_string(), "123.45");
    assert_eq!(num("-123.456").trunc(2).unwrap().to_string(), "-123.45");
    assert_eq!(num("1.999").trunc(0).unwrap().to_string(), "1");
}

#[test]
fn floor_and_ceil() {
    assert_eq!(num("1.2").floor().unwrap(), num("1"));
    assert_eq!(num("-1.2").floor().unwrap(), num("-2"));
    assert_eq!(num("1.2").ceil().unwrap(), num("2"));
    assert_eq!(num("-1.2").ceil().unwrap(), num("-1"));
}

#[test]
fn abs_and_negation() {
    assert_eq!(num("-1.5").abs().to_string(), "1.5");
    assert_eq!(num("-1.5").checked_neg().unwrap().to_string(), "1.5");
    assert_eq!(num("1.5").checked_neg().unwrap().to_string(), "-1.5");
    assert_eq!(num("-0.0").checked_neg().unwrap().to_string(), "0.0");
}

#[test]
fn sqrt_values() {
    assert_eq!(num("2").sqrt().unwrap().to_string(), "1.414213562373095");
    assert_eq!(num("4").sqrt().unwrap().to_string(), "2.000000000000000");
    assert_eq!(num("100").sqrt().unwrap().to_string(), "10.000000000000000");
    assert_eq!(
        num("0.01").sqrt().unwrap().to_string(),
        "0.10000000000000000"
    );
    assert!(num("-1").sqrt().is_err());
    assert_eq!(num("0").sqrt().unwrap(), num("0"));
}

#[test]
fn power_integer_exponent() {
    assert_eq!(num("2").power(10).unwrap(), num("1024"));
    assert_eq!(num("2").power(-1).unwrap(), num("0.5"));
    assert_eq!(num("1.5").power(3).unwrap().to_string(), "3.375");
    assert_eq!(num("-2").power(3).unwrap(), num("-8"));
    assert_eq!(num("10").power(0).unwrap(), num("1"));
    assert!(num("0").power(-1).is_err());
}

#[test]
fn nan_and_infinity_parse_display() {
    assert_eq!(num("NaN").to_string(), "NaN");
    assert_eq!(num("Infinity").to_string(), "Infinity");
    assert_eq!(num("-Infinity").to_string(), "-Infinity");
    assert_eq!(num("+Infinity").to_string(), "Infinity");
    assert_eq!(num("+inf").to_string(), "Infinity");
    assert_eq!(num("inf").to_string(), "Infinity");
    assert!(num("NaN").is_nan());
    assert!(num("Infinity").is_infinite());
    assert!(num("+Infinity").is_infinite());

    // PostgreSQL accepts signed NaN spellings and normalizes them to NaN.
    for input in ["+NaN", "-NaN", "+nan", "-nan", "  -NAN  "] {
        let value = num(input);
        assert!(value.is_nan(), "expected NaN for {input:?}");
        assert_eq!(value.to_string(), "NaN", "display for {input:?}");
    }
}

#[test]
fn nan_and_infinity_ordering() {
    let values = [
        num("-Infinity"),
        num("-100"),
        num("0"),
        num("100"),
        num("Infinity"),
        num("NaN"),
    ];
    for pair in values.windows(2) {
        assert!(pair[0] < pair[1], "{} < {}", pair[0], pair[1]);
    }
    assert_eq!(num("NaN"), num("NaN"));
    assert!(num("NaN") > num("Infinity"));
}

#[test]
fn nan_and_infinity_arithmetic() {
    assert!(num("NaN").checked_add(&num("1")).unwrap().is_nan());
    assert!(
        num("Infinity")
            .checked_add(&num("-Infinity"))
            .unwrap()
            .is_nan()
    );
    assert!(num("Infinity").checked_mul(&num("0")).unwrap().is_nan());
    assert_eq!(
        num("Infinity").checked_mul(&num("-2")).unwrap(),
        num("-Infinity")
    );
    assert_eq!(num("Infinity").sqrt().unwrap(), num("Infinity"));
    assert_eq!(num("-Infinity").abs(), num("Infinity"));
    assert_eq!(num("Infinity").checked_neg().unwrap(), num("-Infinity"));
}

#[test]
fn special_binary_sequences() {
    for (text, expected) in [
        ("NaN", "00000000c0000000"),
        ("Infinity", "00000000d0000000"),
        ("-Infinity", "00000000f0000000"),
    ] {
        let datum = Datum::Numeric(num(text));
        let bytes = TypeIo::to_binary(&datum).unwrap();
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, expected);
        assert_eq!(TypeIo::from_binary(OID_NUMERIC, &bytes).unwrap(), datum);
    }
}

#[test]
fn large_numeric_binary_roundtrip() {
    for text in [X, "-123.4500", "0.0000000000000000000000000001"] {
        let datum = Datum::Numeric(num(text));
        let bytes = TypeIo::to_binary(&datum).unwrap();
        let decoded = TypeIo::from_binary(OID_NUMERIC, &bytes).unwrap();
        assert_eq!(decoded, datum, "binary roundtrip {text}");
    }
}

#[test]
fn numeric_text_io_roundtrip() {
    for text in ["NaN", "Infinity", "-Infinity", X, "-0.0015"] {
        let datum = Datum::Numeric(num(text));
        let rendered = TypeIo::to_text(&datum).unwrap();
        assert_eq!(TypeIo::from_text(OID_NUMERIC, &rendered).unwrap(), datum);
    }
}

#[test]
fn numeric_typmod_large_value() {
    let typmod = TypeIo::typmod_in(OID_NUMERIC, &["10", "2"]).unwrap();
    let value = TypeIo::from_text_typmod(OID_NUMERIC, "12345678901234567890.125", Some(typmod));
    assert_eq!(value.unwrap_err().sqlstate(), "22003");
    let rounded = TypeIo::from_text_typmod(OID_NUMERIC, "1.005", Some(typmod)).unwrap();
    assert_eq!(rounded, Datum::Numeric(num("1.01")));
}
