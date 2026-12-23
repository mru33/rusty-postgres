//! Integration tests for monetary values.

use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::numeric::Numeric;
use rusty_types::oid;

#[test]
fn money_parses_common_forms() {
    assert_eq!(Money::parse("$1,234.56").unwrap().cents(), 123_456);
    assert_eq!(Money::parse("1234.56").unwrap().cents(), 123_456);
    assert_eq!(Money::parse("-$1,234.56").unwrap().cents(), -123_456);
    assert_eq!(Money::parse("$-1,234.56").unwrap().cents(), -123_456);
    assert_eq!(Money::parse("($1,234.56)").unwrap().cents(), -123_456);
    assert_eq!(Money::parse("$0.05").unwrap().cents(), 5);
    assert_eq!(Money::parse(".5").unwrap().cents(), 50);
    assert_eq!(Money::parse("$1.").unwrap().cents(), 100);
}

#[test]
fn money_rounds_extra_fraction_digits() {
    assert_eq!(Money::parse("$1.005").unwrap().cents(), 101);
    assert_eq!(Money::parse("$1.004").unwrap().cents(), 100);
    assert_eq!(Money::parse("-$1.005").unwrap().cents(), -101);
    assert_eq!(Money::parse("-$1.004").unwrap().cents(), -100);
}

#[test]
fn money_rejects_invalid_text() {
    assert!(Money::parse("").is_err());
    assert!(Money::parse("$").is_err());
    assert!(Money::parse("abc").is_err());
    assert!(Money::parse("1.2.3").is_err());
    assert!(Money::parse("($1.00").is_err());
    assert!(Money::parse("$1.0x").is_err());
}

#[test]
fn money_display_is_grouped() {
    assert_eq!(Money::ZERO.to_string(), "$0.00");
    assert_eq!(Money::parse("$1,234.56").unwrap().to_string(), "$1,234.56");
    assert_eq!(Money::from_cents(123_456_789).to_string(), "$1,234,567.89");
    assert_eq!(Money::from_cents(-123_456).to_string(), "-$1,234.56");
    assert_eq!(Money::from_cents(5).to_string(), "$0.05");
}

#[test]
fn money_roundtrips_through_text() {
    for text in ["$0.00", "$1.00", "-$1,234.56", "$999,999,999.99"] {
        let value = Money::parse(text).unwrap();
        assert_eq!(value.to_string(), text);
        assert_eq!(Money::parse(&value.to_string()).unwrap(), value);
    }
}

#[test]
fn money_arithmetic() {
    let ten = Money::parse("$10.00").unwrap();
    let five_fifty = Money::parse("$5.50").unwrap();
    assert_eq!(ten.checked_add(five_fifty).unwrap().to_string(), "$15.50");
    assert_eq!(ten.checked_sub(five_fifty).unwrap().to_string(), "$4.50");
    assert_eq!(ten.checked_mul(3).unwrap().to_string(), "$30.00");
    assert_eq!(ten.checked_neg().unwrap().to_string(), "-$10.00");
    assert_eq!(
        Money::from_cents(i64::MAX).checked_add(Money::from_cents(1)),
        Err(rusty_types::TypeError::NumericOverflow)
    );
}

#[test]
fn money_comparison() {
    assert!(Money::parse("$1.00").unwrap() < Money::parse("$1.01").unwrap());
    assert!(Money::parse("-$1.00").unwrap() < Money::ZERO);
    assert_eq!(Money::parse("$1").unwrap(), Money::parse("$1.00").unwrap());
}

#[test]
fn money_numeric_and_text_casts() {
    let value = Money::parse("$1,234.56").unwrap();
    let numeric: Numeric = value.to_numeric();
    assert_eq!(numeric.to_string(), "1234.56");
    assert_eq!(Money::from_numeric(&numeric).unwrap(), value);
    assert_eq!(
        Money::parse("$0.05").unwrap().to_numeric().to_string(),
        "0.05"
    );
    assert_eq!(value.to_text(), "$1,234.56");
    assert_eq!(Money::parse(&value.to_text()).unwrap(), value);
}

#[test]
fn money_datum_display_and_jsonb() {
    let value = Money::parse("$1,234.56").unwrap();
    let datum = Datum::Money(value);
    assert_eq!(datum.to_string(), "$1,234.56");
    assert_eq!(datum.type_oid(), oid::OID_MONEY);
    assert_eq!(datum.type_name(), "money");
    assert_eq!(datum.to_jsonb().unwrap().to_string(), "1234.56");
    assert_eq!(
        Datum::Money(Money::parse("-$1.50").unwrap())
            .to_jsonb()
            .unwrap()
            .to_string(),
        "-1.5"
    );
}
