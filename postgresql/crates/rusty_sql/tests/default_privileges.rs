//! Tests for parsing and deparsing `ALTER DEFAULT PRIVILEGES`.

use rusty_sql::ast::*;
use rusty_sql::{deparse_statement, parse_sql, roundtrip_ok};

fn parse_one(sql: &str) -> Statement {
    let mut statements = parse_sql(sql).expect("statement should parse");
    assert_eq!(statements.len(), 1, "expected exactly one statement");
    statements.remove(0)
}

fn roundtrip(sql: &str) {
    let statement = parse_one(sql);
    let deparsed = deparse_statement(&statement);
    assert!(
        roundtrip_ok(&statement),
        "round trip failed for {sql:?}\ndeparsed as {deparsed:?}"
    );
}

#[test]
fn grant_default_privileges_shape() {
    let statement = parse_one(
        "ALTER DEFAULT PRIVILEGES FOR USER owner_app IN SCHEMA app, public \
         GRANT SELECT, INSERT ON TABLES TO app, PUBLIC WITH GRANT OPTION",
    );
    let alter = match &statement {
        Statement::AlterDefaultPrivileges(alter) => alter,
        other => panic!("expected ALTER DEFAULT PRIVILEGES, got {other:?}"),
    };
    assert_eq!(alter.for_roles.len(), 1);
    assert_eq!(alter.schemas.len(), 2);
    assert!(!alter.revoke);
    assert!(alter.grant_option);
    assert_eq!(alter.privileges.len(), 2);
    assert_eq!(alter.privileges[0].name, "SELECT");
    assert_eq!(alter.object_type, DefaultPrivilegeObjectType::Tables);
    assert_eq!(alter.grantees.len(), 2);
    assert_eq!(
        deparse_statement(&statement),
        "ALTER DEFAULT PRIVILEGES FOR ROLE owner_app IN SCHEMA app, public \
         GRANT SELECT, INSERT ON TABLES TO app, PUBLIC WITH GRANT OPTION"
    );
    roundtrip(
        "ALTER DEFAULT PRIVILEGES FOR USER owner_app IN SCHEMA app, public \
         GRANT SELECT, INSERT ON TABLES TO app, PUBLIC WITH GRANT OPTION",
    );
}

#[test]
fn revoke_default_privileges_and_all_forms() {
    let alter = match parse_one(
        "ALTER DEFAULT PRIVILEGES REVOKE GRANT OPTION FOR ALL PRIVILEGES \
         ON SEQUENCES FROM app CASCADE",
    ) {
        Statement::AlterDefaultPrivileges(alter) => alter,
        other => panic!("expected ALTER DEFAULT PRIVILEGES, got {other:?}"),
    };
    assert!(alter.for_roles.is_empty());
    assert!(alter.schemas.is_empty());
    assert!(alter.revoke);
    assert!(alter.grant_option);
    assert_eq!(alter.privileges[0].name, "ALL");
    assert_eq!(
        alter.object_type,
        DefaultPrivilegeObjectType::Sequences
    );
    assert_eq!(alter.grantees.len(), 1);

    for (sql, kind) in [
        (
            "ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON FUNCTIONS TO app",
            DefaultPrivilegeObjectType::Functions,
        ),
        (
            "ALTER DEFAULT PRIVILEGES GRANT USAGE ON TYPES TO app",
            DefaultPrivilegeObjectType::Types,
        ),
        (
            "ALTER DEFAULT PRIVILEGES GRANT USAGE ON SCHEMAS TO app",
            DefaultPrivilegeObjectType::Schemas,
        ),
    ] {
        match parse_one(sql) {
            Statement::AlterDefaultPrivileges(alter) => assert_eq!(alter.object_type, kind),
            other => panic!("expected ALTER DEFAULT PRIVILEGES, got {other:?}"),
        }
        roundtrip(sql);
    }
    roundtrip(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA s1 REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC",
    );
}
