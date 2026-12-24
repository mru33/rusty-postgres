//! Integration tests for session and system information functions.

use rusty_funcs::Registry;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INET, OID_INT4, OID_NAME, OID_NAME_ARRAY, OID_TEXT};

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

#[test]
fn current_database_returns_name() {
    let registry = Registry::bootstrap();
    let value = call(&registry, "current_database", &[]);
    assert_eq!(value, Datum::Text("postgres".to_owned()));
    let def = registry.lookup("current_database", &[]).unwrap();
    assert_eq!(def.ret, OID_NAME);
}

#[test]
fn current_schema_returns_public() {
    let registry = Registry::bootstrap();
    let value = call(&registry, "current_schema", &[]);
    assert_eq!(value, Datum::Text("public".to_owned()));
    let def = registry.lookup("current_schema", &[]).unwrap();
    assert_eq!(def.ret, OID_NAME);
}

#[test]
fn current_schemas_includes_implicit_when_requested() {
    let registry = Registry::bootstrap();
    let value = call(&registry, "current_schemas", &[Datum::Bool(true)]);
    assert_eq!(
        value,
        Datum::Array(vec![
            Datum::Text("pg_catalog".to_owned()),
            Datum::Text("public".to_owned()),
        ])
    );
    let def = registry.lookup("current_schemas", &[OID_BOOL]).unwrap();
    assert_eq!(def.ret, OID_NAME_ARRAY);
}

#[test]
fn current_schemas_excludes_implicit_when_false() {
    let registry = Registry::bootstrap();
    let value = call(&registry, "current_schemas", &[Datum::Bool(false)]);
    assert_eq!(value, Datum::Array(vec![Datum::Text("public".to_owned())]));
}

#[test]
fn current_user_and_session_user_return_name() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "current_user", &[]),
        Datum::Text("postgres".to_owned())
    );
    assert_eq!(
        call(&registry, "session_user", &[]),
        Datum::Text("postgres".to_owned())
    );
    assert_eq!(registry.lookup("current_user", &[]).unwrap().ret, OID_NAME);
    assert_eq!(registry.lookup("session_user", &[]).unwrap().ret, OID_NAME);
}

#[test]
fn inet_server_functions_return_null_without_context() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "inet_server_addr", &[]), Datum::Null);
    assert_eq!(call(&registry, "inet_server_port", &[]), Datum::Null);
    assert_eq!(
        registry.lookup("inet_server_addr", &[]).unwrap().ret,
        OID_INET
    );
    assert_eq!(
        registry.lookup("inet_server_port", &[]).unwrap().ret,
        OID_INT4
    );
}

#[test]
fn pg_backend_pid_returns_placeholder() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "pg_backend_pid", &[]), Datum::Int4(0));
    assert_eq!(
        registry.lookup("pg_backend_pid", &[]).unwrap().ret,
        OID_INT4
    );
}

#[test]
fn version_returns_postgres_compatible_shape() {
    let registry = Registry::bootstrap();
    let value = call(&registry, "version", &[]);
    let Datum::Text(text) = value else {
        panic!("expected text datum");
    };
    assert!(text.starts_with("PostgreSQL "));
    assert!(text.contains("Rusty PostgreSQL"));
    let def = registry.lookup("version", &[]).unwrap();
    assert_eq!(def.ret, OID_TEXT);
}

#[test]
fn current_setting_returns_known_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "current_setting", &[Datum::Text("server_version".to_owned())]),
        Datum::Text("16.0".to_owned())
    );
    assert_eq!(
        call(&registry, "current_setting", &[Datum::Text("search_path".to_owned())]),
        Datum::Text("\"$user\", public".to_owned())
    );
    // Case-insensitive lookup.
    assert_eq!(
        call(&registry, "current_setting", &[Datum::Text("SERVER_ENCODING".to_owned())]),
        Datum::Text("UTF8".to_owned())
    );

    let def = registry.lookup("current_setting", &[OID_TEXT]).unwrap();
    assert_eq!(def.ret, OID_TEXT);
}

#[test]
fn current_setting_missing_ok_controls_unknown_behavior() {
    let registry = Registry::bootstrap();
    // Unknown + missing_ok true => NULL.
    assert_eq!(
        call(
            &registry,
            "current_setting",
            &[Datum::Text("no_such_setting".to_owned()), Datum::Bool(true)]
        ),
        Datum::Null
    );

    // Unknown + missing_ok false => error.
    let err = registry
        .call(
            "current_setting",
            &[Datum::Text("no_such_setting".to_owned()), Datum::Bool(false)],
        )
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("unrecognized configuration parameter"));
    assert!(msg.contains("no_such_setting"));

    // 1-arg form also errors for unknown.
    let err = registry
        .call("current_setting", &[Datum::Text("no_such_setting".to_owned())])
        .unwrap_err();
    assert!(err.to_string().contains("unrecognized configuration parameter"));

    let def = registry
        .lookup("current_setting", &[OID_TEXT, OID_BOOL])
        .unwrap();
    assert_eq!(def.ret, OID_TEXT);
}

#[test]
fn set_config_returns_new_value() {
    let registry = Registry::bootstrap();
    let value = call(
        &registry,
        "set_config",
        &[
            Datum::Text("search_path".to_owned()),
            Datum::Text("public".to_owned()),
            Datum::Bool(false),
        ],
    );
    assert_eq!(value, Datum::Text("public".to_owned()));

    let def = registry
        .lookup("set_config", &[OID_TEXT, OID_TEXT, OID_BOOL])
        .unwrap();
    assert_eq!(def.ret, OID_TEXT);
}

#[test]
fn current_setting_null_name_is_strict() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "current_setting", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "set_config",
            &[Datum::Null, Datum::Text("x".to_owned()), Datum::Bool(false)]
        ),
        Datum::Null
    );
}
