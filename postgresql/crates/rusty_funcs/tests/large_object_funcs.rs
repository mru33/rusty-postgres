//! Integration tests for large object (`lo_*`) functions and named `pg_lsn`
//! arithmetic functions.

use std::sync::atomic::{AtomicU64, Ordering};

use rusty_funcs::{FuncError, Registry};
use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    match registry.call(name, args) {
        Ok(value) => panic!("{name}({args:?}) unexpectedly returned {value:?}"),
        Err(error) => error,
    }
}

fn oid(args: &[Datum]) -> u32 {
    match args.first() {
        Some(Datum::Oid(value)) => *value,
        other => panic!("expected oid, got {other:?}"),
    }
}

fn int4(args: &[Datum]) -> i32 {
    match args.first() {
        Some(Datum::Int4(value)) => *value,
        other => panic!("expected int4, got {other:?}"),
    }
}

fn bytes(args: &[Datum]) -> Vec<u8> {
    match args.first() {
        Some(Datum::Bytea(value)) => value.clone(),
        other => panic!("expected bytea, got {other:?}"),
    }
}

fn oid_datum(value: u32) -> Datum {
    Datum::Oid(value)
}

fn lsn(value: &str) -> Datum {
    Datum::PgLsn(PgLsn::parse(value).unwrap())
}

fn numeric(value: i64) -> Datum {
    Datum::Numeric(Numeric::from_i64(value))
}

#[test]
fn lo_from_bytea_get_range_put_and_replace() {
    let registry = Registry::bootstrap();

    let created = call(
        &registry,
        "lo_from_bytea",
        &[oid_datum(0), Datum::Bytea(vec![1, 2])],
    );
    let loid = oid(&[created]);
    assert!(loid >= 16384, "allocated oid {loid}");
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(vec![1, 2])
    );

    // Writing past the end zero-fills the gap.
    assert_eq!(
        call(
            &registry,
            "lo_put",
            &[oid_datum(loid), Datum::Int8(4), Datum::Bytea(vec![5, 6])],
        ),
        Datum::Null
    );
    assert_eq!(
        bytes(&[call(&registry, "lo_get", &[oid_datum(loid)])]),
        vec![1, 2, 0, 0, 5, 6]
    );

    // Reading a fragment does not alter the object.
    assert_eq!(
        call(
            &registry,
            "lo_get",
            &[oid_datum(loid), Datum::Int8(1), Datum::Int4(3)],
        ),
        Datum::Bytea(vec![2, 0, 0])
    );
    assert_eq!(
        bytes(&[call(
            &registry,
            "lo_get",
            &[oid_datum(loid), Datum::Int8(100), Datum::Int4(10)],
        )]),
        Vec::<u8>::new()
    );

    // Writing inside the existing content overwrites it.
    call(
        &registry,
        "lo_put",
        &[oid_datum(loid), Datum::Int8(0), Datum::Bytea(vec![9])],
    );
    assert_eq!(
        bytes(&[call(&registry, "lo_get", &[oid_datum(loid)])]),
        vec![9, 2, 0, 0, 5, 6]
    );

    // A non-zero loid creates or replaces that object.
    let explicit = 71_001;
    assert_eq!(
        call(
            &registry,
            "lo_from_bytea",
            &[oid_datum(explicit), Datum::Bytea(vec![1])],
        ),
        oid_datum(explicit)
    );
    assert_eq!(
        call(
            &registry,
            "lo_from_bytea",
            &[oid_datum(explicit), Datum::Bytea(vec![3, 4])],
        ),
        oid_datum(explicit)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(explicit)]),
        Datum::Bytea(vec![3, 4])
    );
    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(explicit)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(loid)]),
        Datum::Int4(1)
    );
}

#[test]
fn lo_create_creat_and_unlink() {
    let registry = Registry::bootstrap();

    let created = call(&registry, "lo_create", &[oid_datum(0)]);
    let loid = oid(&[created]);
    assert!(loid >= 16384);
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(Vec::new())
    );

    let creat = call(&registry, "lo_creat", &[Datum::Int4(0x0004_0000)]);
    let creat_oid = oid(&[creat]);
    assert!(creat_oid >= 16384);
    assert_ne!(creat_oid, loid);

    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(loid)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(creat_oid)]),
        Datum::Int4(1)
    );

    let error = call_err(&registry, "lo_unlink", &[oid_datum(loid)]);
    assert_eq!(error.sqlstate(), "42704");
    assert!(error.to_string().contains("does not exist"));
}

#[test]
fn descriptor_read_write_seek_tell_truncate_and_close() {
    let registry = Registry::bootstrap();
    let loid = oid(&[call(
        &registry,
        "lo_from_bytea",
        &[oid_datum(0), Datum::Bytea(vec![1, 2, 3, 4, 5])],
    )]);

    let fd = int4(&[call(
        &registry,
        "lo_open",
        &[oid_datum(loid), Datum::Int4(0x0006_0000)],
    )]);
    assert!(fd >= 0);
    assert_eq!(
        call(&registry, "lo_tell", &[Datum::Int4(fd)]),
        Datum::Int4(0)
    );

    assert_eq!(
        call(&registry, "loread", &[Datum::Int4(fd), Datum::Int4(2)]),
        Datum::Bytea(vec![1, 2])
    );
    assert_eq!(
        call(&registry, "lo_tell64", &[Datum::Int4(fd)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(
            &registry,
            "lo_lseek",
            &[Datum::Int4(fd), Datum::Int4(0), Datum::Int4(0)],
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "lowrite",
            &[Datum::Int4(fd), Datum::Bytea(vec![9, 8])],
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "lo_tell", &[Datum::Int4(fd)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(vec![9, 8, 3, 4, 5])
    );

    assert_eq!(
        call(
            &registry,
            "lo_lseek64",
            &[Datum::Int4(fd), Datum::Int8(0), Datum::Int4(2)],
        ),
        Datum::Int8(5)
    );
    assert_eq!(
        call(
            &registry,
            "lo_lseek64",
            &[Datum::Int4(fd), Datum::Int8(-2), Datum::Int4(2)],
        ),
        Datum::Int8(3)
    );
    assert_eq!(
        call(&registry, "loread", &[Datum::Int4(fd), Datum::Int4(10)]),
        Datum::Bytea(vec![4, 5])
    );

    assert_eq!(
        call(
            &registry,
            "lo_truncate",
            &[Datum::Int4(fd), Datum::Int4(3)],
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(vec![9, 8, 3])
    );

    assert_eq!(
        call(
            &registry,
            "lo_truncate64",
            &[Datum::Int4(fd), Datum::Int8(5)],
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(vec![9, 8, 3, 0, 0])
    );

    // Seeking past the end and writing extends with zeros.
    assert_eq!(
        call(
            &registry,
            "lo_lseek",
            &[Datum::Int4(fd), Datum::Int4(5), Datum::Int4(0)],
        ),
        Datum::Int4(5)
    );
    assert_eq!(
        call(
            &registry,
            "lowrite",
            &[Datum::Int4(fd), Datum::Bytea(vec![7, 7])],
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(vec![9, 8, 3, 0, 0, 7, 7])
    );

    assert_eq!(
        call(&registry, "lo_close", &[Datum::Int4(fd)]),
        Datum::Int4(0)
    );
    let error = call_err(&registry, "lo_tell", &[Datum::Int4(fd)]);
    assert_eq!(error.sqlstate(), "42704");
    assert_eq!(
        error.to_string(),
        format!("invalid large-object descriptor: {fd}")
    );

    // Invalid whence and negative target positions.
    let fd = int4(&[call(
        &registry,
        "lo_open",
        &[oid_datum(loid), Datum::Int4(0x0004_0000)],
    )]);
    let error = call_err(
        &registry,
        "lo_lseek",
        &[Datum::Int4(fd), Datum::Int4(0), Datum::Int4(9)],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "invalid whence setting: 9");
    let error = call_err(
        &registry,
        "lo_lseek64",
        &[Datum::Int4(fd), Datum::Int8(-1), Datum::Int4(0)],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(
        error.to_string(),
        "invalid large object seek target: -1"
    );
    assert_eq!(
        call(&registry, "lo_close", &[Datum::Int4(fd)]),
        Datum::Int4(0)
    );

    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(loid)]),
        Datum::Int4(1)
    );
}

#[test]
fn lo_import_and_export_roundtrip() {
    let registry = Registry::bootstrap();
    let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let import_path = std::env::temp_dir().join(format!(
        "rusty_funcs_lo_import_{}_{id}.bin",
        std::process::id()
    ));
    let export_path = std::env::temp_dir().join(format!(
        "rusty_funcs_lo_export_{}_{id}.bin",
        std::process::id()
    ));
    let payload = vec![0_u8, 1, 2, 250, 255];
    std::fs::write(&import_path, &payload).expect("write import fixture");

    let import_text = Datum::Text(import_path.to_string_lossy().into_owned());
    let loid = oid(&[call(&registry, "lo_import", &[import_text.clone()])]);
    assert!(loid >= 16384);
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(loid)]),
        Datum::Bytea(payload.clone())
    );

    let explicit = 71_002;
    assert_eq!(
        call(
            &registry,
            "lo_import",
            &[import_text.clone(), oid_datum(explicit)],
        ),
        oid_datum(explicit)
    );
    assert_eq!(
        call(&registry, "lo_get", &[oid_datum(explicit)]),
        Datum::Bytea(payload.clone())
    );

    let export_text = Datum::Text(export_path.to_string_lossy().into_owned());
    assert_eq!(
        call(
            &registry,
            "lo_export",
            &[oid_datum(loid), export_text.clone()],
        ),
        Datum::Int4(1)
    );
    assert_eq!(
        std::fs::read(&export_path).expect("read exported file"),
        payload
    );

    let missing_path = std::env::temp_dir().join(format!(
        "rusty_funcs_lo_missing_{}_{id}.bin",
        std::process::id()
    ));
    let error = call_err(
        &registry,
        "lo_import",
        &[Datum::Text(missing_path.to_string_lossy().into_owned())],
    );
    assert_eq!(error.sqlstate(), "58P01");
    assert!(
        error.to_string().contains("could not open file"),
        "{error}"
    );
    assert!(
        error.to_string().contains("for reading"),
        "{error}"
    );

    let bad_export = std::env::temp_dir()
        .join(format!("rusty_funcs_lo_missing_dir_{}_{id}", std::process::id()))
        .join("out.bin");
    let error = call_err(
        &registry,
        "lo_export",
        &[
            oid_datum(loid),
            Datum::Text(bad_export.to_string_lossy().into_owned()),
        ],
    );
    assert_eq!(error.sqlstate(), "58P01");
    assert!(error.to_string().contains("could not open file"), "{error}");

    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(loid)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(explicit)]),
        Datum::Int4(1)
    );
    let error = call_err(
        &registry,
        "lo_export",
        &[oid_datum(loid), export_text],
    );
    assert_eq!(error.sqlstate(), "42704");

    let _ = std::fs::remove_file(&import_path);
    let _ = std::fs::remove_file(&export_path);
}

#[test]
fn large_object_errors_and_strictness() {
    let registry = Registry::bootstrap();
    let missing = 71_099;
    for (name, args) in [
        ("lo_get", vec![oid_datum(missing)]),
        (
            "lo_put",
            vec![oid_datum(missing), Datum::Int8(0), Datum::Bytea(vec![1])],
        ),
        ("lo_open", vec![oid_datum(missing), Datum::Int4(0)]),
        ("lo_unlink", vec![oid_datum(missing)]),
    ] {
        let error = call_err(&registry, name, &args);
        assert_eq!(error.sqlstate(), "42704", "{name}");
        assert_eq!(
            error.to_string(),
            format!("large object {missing} does not exist"),
            "{name}"
        );
    }

    let loid = oid(&[call(
        &registry,
        "lo_from_bytea",
        &[oid_datum(0), Datum::Bytea(vec![1, 2, 3])],
    )]);
    let error = call_err(
        &registry,
        "lo_get",
        &[oid_datum(loid), Datum::Int8(0), Datum::Int4(-1)],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "requested length cannot be negative");

    let error = call_err(
        &registry,
        "lo_put",
        &[oid_datum(loid), Datum::Int8(-1), Datum::Bytea(vec![1])],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(
        error.to_string(),
        "invalid large object seek target: -1"
    );

    assert_eq!(
        call(&registry, "lo_get", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "lo_from_bytea", &[Datum::Null, Datum::Bytea(vec![1])]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "lo_unlink", &[oid_datum(loid)]),
        Datum::Int4(1)
    );
}

#[test]
fn pg_lsn_named_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_lsn_mi", &[lsn("0/200"), lsn("0/100")]),
        Datum::Numeric(Numeric::from_i64(256))
    );
    assert_eq!(
        call(&registry, "pg_lsn_mi", &[lsn("0/100"), lsn("0/200")]),
        Datum::Numeric(Numeric::from_i64(-256))
    );
    assert_eq!(
        call(&registry, "pg_lsn_pli", &[lsn("0/100"), numeric(16)]),
        lsn("0/110")
    );
    assert_eq!(
        call(&registry, "pg_lsn_pli", &[lsn("0/100"), numeric(-16)]),
        lsn("0/F0")
    );
    assert_eq!(
        call(&registry, "pg_lsn_mii", &[lsn("0/200"), numeric(16)]),
        lsn("0/1F0")
    );
    assert_eq!(
        call(&registry, "pg_lsn_mii", &[lsn("0/200"), numeric(-16)]),
        lsn("0/210")
    );
    assert_eq!(
        call_err(&registry, "pg_lsn_pli", &[lsn("0/1"), numeric(-2)]),
        FuncError::Overflow
    );
    assert_eq!(
        call(&registry, "pg_lsn_pli", &[lsn("0/1"), Datum::Null]),
        Datum::Null
    );
}
