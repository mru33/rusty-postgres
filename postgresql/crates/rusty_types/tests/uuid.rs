//! Integration tests for UUID values.

use rusty_types::datum::Datum;
use rusty_types::oid;
use rusty_types::uuid::Uuid;

#[test]
fn uuid_parse_and_display() {
    let text = "550e8400-e29b-41d4-a716-446655440000";
    let uuid: Uuid = text.parse().unwrap();
    assert_eq!(uuid.to_string(), text);
    assert_eq!(uuid.version(), 4);
    assert_eq!(uuid.variant(), 2);
}

#[test]
fn uuid_accepts_uppercase_braces_and_bare_hex() {
    let expected = Uuid::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    assert_eq!(
        Uuid::parse("550E8400-E29B-41D4-A716-446655440000").unwrap(),
        expected
    );
    assert_eq!(
        Uuid::parse("{550e8400-e29b-41d4-a716-446655440000}").unwrap(),
        expected
    );
    assert_eq!(
        Uuid::parse("550e8400e29b41d4a716446655440000").unwrap(),
        expected
    );
}

#[test]
fn uuid_rejects_invalid_text() {
    assert!(Uuid::parse("").is_err());
    assert!(Uuid::parse("550e8400-e29b-41d4-a716-44665544000").is_err());
    assert!(Uuid::parse("550e8400-e29b-41d4-a716-4466554400000").is_err());
    assert!(Uuid::parse("550e8400-e29b41d4-a716-446655440000").is_err());
    assert!(Uuid::parse("550e8400-e29b-41d4-a716-44665544000z").is_err());
}

#[test]
fn uuid_v4_generation() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    assert_eq!(first.version(), 4);
    assert_eq!(first.variant(), 2);
    assert_eq!(second.version(), 4);
    assert_ne!(first, second);
    assert_eq!(first.to_string().parse::<Uuid>().unwrap(), first);
}

#[test]
fn uuid_nil_and_datum() {
    assert_eq!(
        Uuid::NIL.to_string(),
        "00000000-0000-0000-0000-000000000000"
    );
    assert_eq!(Uuid::default(), Uuid::NIL);
    let datum = Datum::Uuid(Uuid::NIL);
    assert_eq!(datum.to_string(), "00000000-0000-0000-0000-000000000000");
    assert_eq!(datum.type_oid(), oid::OID_UUID);
    assert_eq!(datum.type_name(), "uuid");
}
