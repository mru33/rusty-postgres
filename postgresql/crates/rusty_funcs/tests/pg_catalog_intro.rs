use rusty_funcs::Registry;
use rusty_types::datum::Datum;
use rusty_types::oid::OID_OID;

#[test]
fn pg_catalog_stubs_return_null() {
    let registry = Registry::bootstrap();
    let names = [
        "pg_get_functiondef",
        "pg_get_viewdef",
        "pg_get_indexdef",
        "pg_get_constraintdef",
        "pg_get_tabledef",
        "pg_get_function_arguments",
        "pg_get_function_result",
        "pg_get_function_identity_arguments",
        "pg_get_ruledef",
        "pg_get_triggerdef",
        "pg_get_partkeydef",
        "pg_get_partconstrdef",
    ];
    for name in names {
        let result = registry.call(name, &[Datum::Oid(1)]).unwrap();
        assert_eq!(result, Datum::Null, "{name}");
    }
    assert_eq!(registry.call("pg_get_serial_sequence", &[Datum::Text("t".into()), Datum::Text("c".into())]).unwrap(), Datum::Null);
    assert_eq!(
        registry.call("pg_get_userbyid", &[Datum::Oid(1)]).unwrap(),
        Datum::Text("postgres".to_owned())
    );
    assert_eq!(
        registry.call("pg_get_userbyid", &[Datum::Oid(0)]).unwrap(),
        Datum::Text("unknown".to_owned())
    );
    assert_eq!(registry.call("pg_get_replica_identity_index", &[Datum::Oid(1)]).unwrap(), Datum::Null);
    assert_eq!(registry.call("pg_get_replica_identity", &[Datum::Oid(1)]).unwrap(), Datum::Null);
    let _ = OID_OID;
}
