//! Integration tests for bit strings, macaddr8, and their TypeIo formats.

use rusty_types::bitstring::BitString;
use rusty_types::datum::Datum;
use rusty_types::network::{MacAddr, MacAddr8};
use rusty_types::oid::{OID_BIT, OID_MACADDR8, OID_VARBIT};
use rusty_types::typeio::TypeIo;

fn bits(text: &str) -> BitString {
    BitString::parse(text).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks_exact(2)
        .map(|chunk| u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn parse_display_forms() {
    assert_eq!(bits("1010").to_string(), "1010");
    assert_eq!(bits("B'1010'").to_string(), "1010");
    assert_eq!(bits("b'1010'").to_string(), "1010");
    assert_eq!(bits("X'af'").to_string(), "10101111");
    assert_eq!(bits("").length(), 0);
}

#[test]
fn parse_rejects_invalid() {
    assert!(BitString::parse("1020").is_err());
    assert!(BitString::parse("B'101").is_err());
    assert!(BitString::parse("X'zz'").is_err());
}

#[test]
fn length_bytes_and_bit_access() {
    let value = bits("1010");
    assert_eq!(value.length(), 4);
    assert_eq!(value.as_bytes(), &[0xa0]);
    assert_eq!(value.bit(0), Some(true));
    assert_eq!(value.bit(1), Some(false));
    assert_eq!(value.bit(4), None);
}

#[test]
fn get_and_set_bit() {
    let mut value = bits("1010");
    assert_eq!(value.get_bit(2), Ok(true));
    assert!(value.get_bit(4).is_err());
    value.set_bit(1, true).unwrap();
    assert_eq!(value.to_string(), "1110");
    value.set_bit(1, false).unwrap();
    assert_eq!(value.to_string(), "1010");
    assert!(value.set_bit(-1, true).is_err());
}

#[test]
fn bit_count_counts_ones() {
    assert_eq!(bits("10101111").bit_count(), 6);
    assert_eq!(bits("0000").bit_count(), 0);
}

#[test]
fn bitwise_operations() {
    let left = bits("1010");
    let right = bits("1100");
    assert_eq!((&left & &right).unwrap().to_string(), "1000");
    assert_eq!((&left | &right).unwrap().to_string(), "1110");
    assert_eq!((&left ^ &right).unwrap().to_string(), "0110");
    assert_eq!((!&left).to_string(), "0101");
}

#[test]
fn bitwise_length_mismatch() {
    let left = bits("101");
    let right = bits("10");
    assert!(left.and(&right).is_err());
    assert!(left.or(&right).is_err());
    assert!(left.xor(&right).is_err());
}

#[test]
fn shifts_preserve_length() {
    let value = bits("1010");
    assert_eq!(value.shift_left(1).to_string(), "0100");
    assert_eq!(value.shift_right(1).to_string(), "0101");
    assert_eq!(value.shift_left(-1).to_string(), "0101");
    assert_eq!(value.shift_right(-1).to_string(), "0100");
    assert_eq!((&value << 1).to_string(), "0100");
    assert_eq!((&value >> 1).to_string(), "0101");
}

#[test]
fn shift_beyond_length_is_zero() {
    let value = bits("1010");
    assert_eq!(value.shift_left(10).to_string(), "0000");
    assert_eq!(value.shift_right(10).to_string(), "0000");
}

#[test]
fn concatenation() {
    assert_eq!(bits("1010").concat(&bits("1100")).to_string(), "10101100");
    assert_eq!(bits("").concat(&bits("1")).to_string(), "1");
}

#[test]
fn substring_semantics() {
    let value = bits("10101100");
    assert_eq!(value.substring(3, Some(2)).to_string(), "10");
    assert_eq!(value.substring(7, None).to_string(), "00");
    assert_eq!(value.substring(0, Some(3)).to_string(), "10");
    assert_eq!(value.substring(20, Some(1)).to_string(), "");
}

#[test]
fn position_semantics() {
    let value = bits("10101100");
    assert_eq!(value.position(&bits("011")), 4);
    assert_eq!(value.position(&bits("11")), 5);
    assert_eq!(value.position(&bits("000")), 0);
    assert_eq!(value.position(&bits("100")), 6);
    assert_eq!(value.position(&bits("1111")), 0);
    assert_eq!(value.position(&bits("")), 1);
}

#[test]
fn ordering_is_bits_then_length() {
    assert!(bits("0") < bits("1"));
    assert!(bits("1") < bits("10"));
    assert!(bits("10") < bits("11"));
    assert_eq!(bits("10"), bits("10"));
}

#[test]
fn integer_casts() {
    assert_eq!(bits("101").to_i32(), Some(5));
    assert_eq!(bits("11111111").to_i64(), Some(255));
    assert_eq!(BitString::from_i32(5, 4).unwrap().to_string(), "0101");
    assert_eq!(BitString::from_i64(-1, 8).unwrap().to_string(), "11111111");
    assert!(BitString::from_i64(0, 65).is_err());
    assert_eq!(bits("1".repeat(65).as_str()).to_i64(), None);
}

#[test]
fn bytea_casts() {
    let value = bits("1010");
    assert_eq!(value.to_bytea(), vec![0xa0]);
    assert_eq!(BitString::from_bytea(&[0xa0]).to_string(), "10100000");
}

#[test]
fn typmod_bit_exact_length() {
    let typmod = TypeIo::typmod_in(OID_BIT, &["3"]).unwrap();
    assert_eq!(typmod, 3);
    assert_eq!(TypeIo::typmod_out(OID_BIT, typmod).unwrap(), "(3)");
    let error = TypeIo::from_text_typmod(OID_BIT, "1010", Some(typmod)).unwrap_err();
    assert_eq!(error.sqlstate(), "22026");
    assert_eq!(
        TypeIo::from_text_typmod(OID_BIT, "101", Some(typmod)).unwrap(),
        Datum::Bit(bits("101"))
    );
}

#[test]
fn typmod_bit_coercion_pads_and_truncates() {
    let typmod = TypeIo::typmod_in(OID_BIT, &["3"]).unwrap();
    assert_eq!(
        TypeIo::coerce_typmod(OID_BIT, Datum::Bit(bits("1010")), Some(typmod)).unwrap(),
        Datum::Bit(bits("101"))
    );
    assert_eq!(
        TypeIo::coerce_typmod(OID_BIT, Datum::Bit(bits("1")), Some(typmod)).unwrap(),
        Datum::Bit(bits("100"))
    );
}

#[test]
fn typmod_varbit_maximum() {
    let typmod = TypeIo::typmod_in(OID_VARBIT, &["3"]).unwrap();
    let error = TypeIo::from_text_typmod(OID_VARBIT, "1010", Some(typmod)).unwrap_err();
    assert_eq!(error.sqlstate(), "22001");
    assert_eq!(
        TypeIo::coerce_typmod(OID_VARBIT, Datum::VarBit(bits("1010")), Some(typmod)).unwrap(),
        Datum::VarBit(bits("101"))
    );
    assert_eq!(
        TypeIo::from_text_typmod(OID_VARBIT, "10", Some(typmod)).unwrap(),
        Datum::VarBit(bits("10"))
    );
}

#[test]
fn typmod_rejects_zero_length() {
    assert!(TypeIo::typmod_in(OID_BIT, &["0"]).is_err());
    assert!(TypeIo::typmod_in(OID_VARBIT, &[]).is_err());
}

#[test]
fn bit_binary_known_hex() {
    let datum = Datum::Bit(bits("1010"));
    assert_eq!(TypeIo::to_binary(&datum).unwrap(), hex("00000004a0"));
    let datum = Datum::VarBit(bits("101"));
    assert_eq!(TypeIo::to_binary(&datum).unwrap(), hex("00000003a0"));
}

#[test]
fn bit_binary_roundtrips() {
    for (oid, datum) in [
        (OID_BIT, Datum::Bit(bits("1010110011110000"))),
        (OID_VARBIT, Datum::VarBit(bits("1"))),
        (OID_VARBIT, Datum::VarBit(bits(""))),
    ] {
        let bytes = TypeIo::to_binary_oid(oid, &datum).unwrap();
        assert_eq!(TypeIo::from_binary(oid, &bytes).unwrap(), datum);
    }
    assert!(TypeIo::from_binary(OID_BIT, &hex("00000003a0")).is_ok());
    assert!(TypeIo::from_binary(OID_BIT, &hex("00000004a0a0")).is_err());
}

#[test]
fn bit_text_roundtrips() {
    for oid in [OID_BIT, OID_VARBIT] {
        let datum = TypeIo::from_text(oid, "B'1010'").unwrap();
        assert_eq!(TypeIo::to_text(&datum).unwrap(), "1010");
        assert_eq!(TypeIo::from_text(oid, "1010").unwrap(), datum);
    }
}

#[test]
fn macaddr8_parsing_and_display() {
    let value: MacAddr8 = "08:00:2b:01:02:03:04:05".parse().unwrap();
    assert_eq!(value.to_string(), "08:00:2b:01:02:03:04:05");
    assert_eq!("08002b0102030405".parse::<MacAddr8>().unwrap(), value);
}

#[test]
fn macaddr8_expands_six_byte_input() {
    let six: MacAddr8 = "08:00:2b:01:02:03".parse().unwrap();
    assert_eq!(six.to_string(), "08:00:2b:ff:fe:01:02:03");
    let mac: MacAddr = "08:00:2b:01:02:03".parse().unwrap();
    assert_eq!(MacAddr8::from(mac), six);
}

#[test]
fn macaddr8_rejects_invalid() {
    assert!("08:00:2b:01:02:03:04".parse::<MacAddr8>().is_err());
    assert!("08:00:2b:01:02:zz:04:05".parse::<MacAddr8>().is_err());
}

#[test]
fn datum_metadata_display_and_jsonb() {
    let bit = Datum::Bit(bits("1010"));
    assert_eq!(bit.type_oid(), 1560);
    assert_eq!(bit.type_name(), "bit");
    assert_eq!(bit.to_string(), "1010");
    assert_eq!(bit.to_jsonb().unwrap().to_string(), "\"1010\"");
    let varbit = Datum::VarBit(bits("1"));
    assert_eq!(varbit.type_oid(), 1562);
    assert_eq!(varbit.type_name(), "varbit");
    let mac = Datum::MacAddr8("08:00:2b:ff:fe:01:02:03".parse().unwrap());
    assert_eq!(mac.type_oid(), 774);
    assert_eq!(mac.type_name(), "macaddr8");
    assert_eq!(mac.to_string(), "08:00:2b:ff:fe:01:02:03");
}

#[test]
fn macaddr8_typeio() {
    let value: MacAddr8 = "08:00:2b:01:02:03:04:05".parse().unwrap();
    let datum = Datum::MacAddr8(value);
    assert_eq!(TypeIo::to_binary(&datum).unwrap(), hex("08002b0102030405"));
    assert_eq!(
        TypeIo::from_text(OID_MACADDR8, "08:00:2b:01:02:03:04:05").unwrap(),
        datum
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_MACADDR8, &bytes).unwrap(), datum);
}
