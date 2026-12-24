//! Integration tests for catalog and utility types.

use rusty_types::catalog::{
    Cid, DomainType, EnumType, Int2Vector, NameRegistry, OidVector, PgLsn, RegClass, RegKind,
    RegNamespace, RegProc, RegRole, RegType, Tid, Xid, Xid8,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_CID, OID_INT2VECTOR, OID_OIDVECTOR, OID_PG_LSN, OID_REGCLASS, OID_REGNAMESPACE,
    OID_REGPROC, OID_REGROLE, OID_REGTYPE, OID_TID, OID_XID, OID_XID8,
};
use rusty_types::typeio::TypeIo;

/// Decodes a hex string.
fn hex(text: &str) -> Vec<u8> {
    let text: String = text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    text.as_bytes()
        .chunks_exact(2)
        .map(|chunk| {
            let chunk = std::str::from_utf8(chunk).unwrap();
            u8::from_str_radix(chunk, 16).unwrap()
        })
        .collect()
}

/// Asserts an explicit-OID binary encoding.
fn assert_binary_oid(oid: u32, datum: &Datum, expected: &str) {
    assert_eq!(TypeIo::to_binary_oid(oid, datum).unwrap(), hex(expected));
}

/// A resolver used by the regclass tests.
struct Resolver;

impl NameRegistry for Resolver {
    fn lookup_name(&self, kind: RegKind, name: &str) -> Option<u32> {
        if kind == RegKind::Class && name == "users" {
            Some(16_384)
        } else {
            None
        }
    }

    fn lookup_oid(&self, kind: RegKind, oid: u32) -> Option<String> {
        if kind == RegKind::Class && oid == 16_384 {
            Some("users".to_owned())
        } else {
            None
        }
    }
}

#[test]
fn tid_parse_and_display() {
    let tid: Tid = "(10,20)".parse().unwrap();
    assert_eq!(tid, Tid::new(10, 20));
    assert_eq!(tid.to_string(), "(10,20)");
    assert_eq!("10,20".parse::<Tid>().unwrap(), tid);
    assert_eq!(Tid::new(1, 2).to_string(), "(1,2)");
}

#[test]
fn tid_binary() {
    let datum = Datum::Tid(Tid::new(1, 2));
    assert_binary_oid(OID_TID, &datum, "000000010002");
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_TID, &bytes).unwrap(), datum);
}

#[test]
fn xid_and_xid8_binary() {
    assert_binary_oid(OID_XID, &Datum::Xid(Xid(1)), "00000001");
    assert_binary_oid(OID_XID8, &Datum::Xid8(Xid8(1)), "0000000000000001");
    assert_eq!(
        TypeIo::from_binary(OID_XID, &hex("ffffffff")).unwrap(),
        Datum::Xid(Xid(u32::MAX))
    );
    assert_eq!(
        TypeIo::from_binary(OID_XID8, &hex("0000000000000002")).unwrap(),
        Datum::Xid8(Xid8(2))
    );
}

#[test]
fn cid_binary() {
    assert_binary_oid(OID_CID, &Datum::Cid(Cid(5)), "00000005");
    assert_eq!(
        TypeIo::from_binary(OID_CID, &hex("00000005")).unwrap(),
        Datum::Cid(Cid(5))
    );
}

#[test]
fn pg_lsn_parse_and_display() {
    assert_eq!(PgLsn::parse("16/B374D848").unwrap().0, 0x16_b374_d848);
    assert_eq!(PgLsn::parse("0/0").unwrap().to_string(), "0/0");
    assert_eq!(
        PgLsn::parse("16/B374D848").unwrap().to_string(),
        "16/B374D848"
    );
    assert_eq!(PgLsn::parse("a/ff").unwrap().to_string(), "A/FF");
}

#[test]
fn pg_lsn_binary() {
    let datum = Datum::PgLsn(PgLsn::parse("16/B374D848").unwrap());
    assert_binary_oid(OID_PG_LSN, &datum, "00000016b374d848");
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_PG_LSN, &bytes).unwrap(), datum);
}

#[test]
fn pg_lsn_arithmetic() {
    let base = PgLsn::parse("1/0").unwrap();
    assert_eq!(base.checked_add(0x100).unwrap().0, base.0 + 0x100);
    assert_eq!(base.checked_sub(1).unwrap().0, base.0 - 1);
    assert_eq!(base.difference(PgLsn(1)), i128::from(base.0) - 1);
    assert_eq!(base - PgLsn(1), i128::from(base.0) - 1);
    assert_eq!(PgLsn(0).checked_sub(1), None);
    assert_eq!(PgLsn(u64::MAX).checked_add(1), None);
}

#[test]
fn oidvector_text_and_binary() {
    let vector: OidVector = "1 2 3".parse().unwrap();
    assert_eq!(vector.to_string(), "1 2 3");
    assert_binary_oid(
        OID_OIDVECTOR,
        &Datum::OidVector(vector.clone()),
        "00000003000000010000000200000003",
    );
    let bytes = TypeIo::to_binary(&Datum::OidVector(vector.clone())).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_OIDVECTOR, &bytes).unwrap(),
        Datum::OidVector(vector)
    );
}

#[test]
fn int2vector_text_and_binary() {
    let vector: Int2Vector = "1 -2".parse().unwrap();
    assert_eq!(vector.to_string(), "1 -2");
    assert_binary_oid(
        OID_INT2VECTOR,
        &Datum::Int2Vector(vector.clone()),
        "000000020001fffe",
    );
    let bytes = TypeIo::to_binary(&Datum::Int2Vector(vector.clone())).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_INT2VECTOR, &bytes).unwrap(),
        Datum::Int2Vector(vector)
    );
}

#[test]
fn regclass_numeric_without_resolver() {
    let regclass: RegClass = "1259".parse().unwrap();
    assert_eq!(regclass.oid(), 1259);
    assert_eq!(regclass.to_string(), "1259");
    assert_eq!(regclass.to_text(None), "1259");
}

#[test]
fn regclass_resolves_names_with_registry() {
    let resolver = Resolver;
    let regclass = RegClass::parse("users", Some(&resolver)).unwrap();
    assert_eq!(regclass.oid(), 16_384);
    assert_eq!(regclass.to_text(Some(&resolver)), "users");
    assert_eq!(regclass.to_text(None), "16384");
}

#[test]
fn regclass_rejects_unknown_name_without_registry() {
    assert!(RegClass::parse("users", None).is_err());
    assert!(RegClass::parse("users", Some(&Resolver)).is_ok());
}

#[test]
fn reg_type_family_binary() {
    for (oid, datum) in [
        (OID_REGCLASS, Datum::RegClass(RegClass(1259))),
        (OID_REGTYPE, Datum::RegType(RegType(25))),
        (OID_REGPROC, Datum::RegProc(RegProc(1))),
        (OID_REGNAMESPACE, Datum::RegNamespace(RegNamespace(11))),
        (OID_REGROLE, Datum::RegRole(RegRole(10))),
    ] {
        let bytes = TypeIo::to_binary_oid(oid, &datum).unwrap();
        assert_eq!(TypeIo::from_binary(oid, &bytes).unwrap(), datum);
    }
    assert_binary_oid(OID_REGCLASS, &Datum::RegClass(RegClass(1259)), "000004eb");
}

#[test]
fn ordering_of_tid_xid_and_pg_lsn() {
    assert!(Tid::new(1, 2) < Tid::new(1, 3));
    assert!(Tid::new(1, 3) < Tid::new(2, 0));
    assert!(Xid(1) < Xid(2));
    assert!(PgLsn::parse("0/1").unwrap() < PgLsn::parse("0/2").unwrap());
    assert!(PgLsn::parse("0/ffffffff").unwrap() < PgLsn::parse("1/0").unwrap());
}

#[test]
fn datum_type_metadata_and_display() {
    let cases = [
        (Datum::Tid(Tid::new(1, 2)), 27, "tid", "(1,2)"),
        (Datum::Xid(Xid(7)), 28, "xid", "7"),
        (Datum::Xid8(Xid8(7)), 5069, "xid8", "7"),
        (Datum::Cid(Cid(7)), 29, "cid", "7"),
        (
            Datum::OidVector(OidVector(vec![1, 2])),
            30,
            "oidvector",
            "1 2",
        ),
        (
            Datum::Int2Vector(Int2Vector(vec![1, -2])),
            22,
            "int2vector",
            "1 -2",
        ),
        (Datum::PgLsn(PgLsn(0x1_0000_0000)), 3220, "pg_lsn", "1/0"),
        (Datum::RegClass(RegClass(1259)), 2205, "regclass", "1259"),
        (Datum::RegType(RegType(25)), 2206, "regtype", "25"),
        (Datum::RegProc(RegProc(1)), 24, "regproc", "1"),
        (
            Datum::RegNamespace(RegNamespace(11)),
            4089,
            "regnamespace",
            "11",
        ),
        (Datum::RegRole(RegRole(10)), 4096, "regrole", "10"),
    ];
    for (datum, oid, name, display) in cases {
        assert_eq!(datum.type_oid(), oid);
        assert_eq!(datum.type_name(), name);
        assert_eq!(datum.to_string(), display);
    }
}

#[test]
fn datum_to_jsonb() {
    assert_eq!(
        Datum::Tid(Tid::new(1, 2)).to_jsonb().unwrap().to_string(),
        "\"(1,2)\""
    );
    assert_eq!(Datum::Xid(Xid(7)).to_jsonb().unwrap().to_string(), "7");
    assert_eq!(
        Datum::OidVector(OidVector(vec![1, 2]))
            .to_jsonb()
            .unwrap()
            .to_string(),
        "[1, 2]"
    );
    assert_eq!(
        Datum::PgLsn(PgLsn(1)).to_jsonb().unwrap().to_string(),
        "\"0/1\""
    );
    assert_eq!(
        Datum::RegClass(RegClass(1259))
            .to_jsonb()
            .unwrap()
            .to_string(),
        "1259"
    );
}

#[test]
fn text_and_binary_roundtrips() {
    let cases = [
        (OID_TID, Datum::Tid(Tid::new(4, 5))),
        (OID_XID, Datum::Xid(Xid(42))),
        (OID_XID8, Datum::Xid8(Xid8(u64::MAX))),
        (OID_CID, Datum::Cid(Cid(42))),
        (OID_OIDVECTOR, Datum::OidVector(OidVector(vec![10, 20]))),
        (OID_INT2VECTOR, Datum::Int2Vector(Int2Vector(vec![-1, 2]))),
        (OID_PG_LSN, Datum::PgLsn(PgLsn::parse("1/2").unwrap())),
        (OID_REGCLASS, Datum::RegClass(RegClass(1259))),
        (OID_REGTYPE, Datum::RegType(RegType(25))),
        (OID_REGPROC, Datum::RegProc(RegProc(1))),
        (OID_REGNAMESPACE, Datum::RegNamespace(RegNamespace(11))),
        (OID_REGROLE, Datum::RegRole(RegRole(10))),
    ];
    for (oid, datum) in cases {
        let binary = TypeIo::to_binary_oid(oid, &datum).unwrap();
        assert_eq!(TypeIo::from_binary(oid, &binary).unwrap(), datum);
        let text = TypeIo::to_text(&datum).unwrap();
        assert_eq!(TypeIo::from_text(oid, &text).unwrap(), datum);
    }
}

#[test]
fn invalid_inputs() {
    assert!("1".parse::<Tid>().is_err());
    assert!("(1,x)".parse::<Tid>().is_err());
    assert!("-1".parse::<Xid>().is_err());
    assert!("-1".parse::<Xid8>().is_err());
    assert!("xyz".parse::<PgLsn>().is_err());
    assert!("1/".parse::<PgLsn>().is_err());
    assert!("1 a".parse::<OidVector>().is_err());
    assert!("1 40000".parse::<Int2Vector>().is_err());
}

#[test]
fn enum_sort_order_roundtrip() {
    let value = EnumType::new(16_384, vec!["red".to_owned(), "green".to_owned()]).unwrap();
    assert_eq!(value.sort_order("green"), Some(1));
    assert_eq!(value.label(1), Some("green"));
    assert_eq!(value.validate_label("red"), Ok(0));
}

#[test]
fn enum_rejects_duplicate_labels() {
    let error = EnumType::new(16_384, vec!["red".to_owned(), "red".to_owned()]).unwrap_err();
    assert!(matches!(error, rusty_types::TypeError::InvalidInput(_)));
}

#[test]
fn enum_rejects_unknown_label() {
    let value = EnumType::new(16_384, vec!["red".to_owned()]).unwrap();
    assert!(value.validate_label("blue").is_err());
}

#[test]
fn datum_enum_display_and_jsonb() {
    let datum = Datum::Enum {
        oid: 16_384,
        label: "red".to_owned(),
    };
    assert_eq!(datum.to_string(), "red");
    assert_eq!(datum.type_oid(), 16_384);
    assert_eq!(datum.type_name(), "enum");
    assert_eq!(datum.to_jsonb().unwrap().to_string(), "\"red\"");
}

#[test]
fn domain_not_null_validation() {
    let domain = DomainType::new(Datum::Int4(1).type_oid()).with_not_null(true);
    assert!(domain.validate(&Datum::Null, |_, _| Ok(true)).is_err());
    let domain = domain.with_not_null(false);
    assert!(domain.validate(&Datum::Null, |_, _| Ok(true)).is_ok());
}

#[test]
fn domain_base_type_validation() {
    let domain = DomainType::new(Datum::Int4(1).type_oid());
    assert!(domain.validate(&Datum::Int4(1), |_, _| Ok(true)).is_ok());
    assert!(
        domain
            .validate(&Datum::Text("x".to_owned()), |_, _| Ok(true))
            .is_err()
    );
}

#[test]
fn domain_check_hooks() {
    let mut domain = DomainType::new(Datum::Int4(1).type_oid());
    domain.add_check("positive");
    assert!(
        domain
            .validate(&Datum::Int4(1), |check, value| {
                assert_eq!(check, "positive");
                Ok(matches!(value, Datum::Int4(value) if *value > 0))
            })
            .is_ok()
    );
    assert!(domain.validate(&Datum::Int4(-1), |_, _| Ok(false)).is_err());
}

#[test]
fn domain_stores_default() {
    let domain = DomainType::new(Datum::Int4(1).type_oid()).with_default("42");
    assert_eq!(domain.default.as_deref(), Some("42"));
    assert!(domain.checks.is_empty());
}

#[test]
fn malformed_binary() {
    assert!(TypeIo::from_binary(OID_TID, &hex("0000000100")).is_err());
    assert!(TypeIo::from_binary(OID_XID, &hex("000000")).is_err());
    assert!(TypeIo::from_binary(OID_OIDVECTOR, &hex("00000005")).is_err());
    assert!(TypeIo::from_binary(OID_OIDVECTOR, &hex("ffffffff")).is_err());
    assert!(TypeIo::from_binary(OID_INT2VECTOR, &hex("00000002 0001")).is_err());
    assert!(TypeIo::from_binary(OID_XID8, &hex("000000000000000001")).is_err());
}
