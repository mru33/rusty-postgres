//! Tests for foreign servers, extensions of the DDL surface and partitioning.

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
fn create_server_shape() {
    let server = match parse_one(
        "CREATE SERVER IF NOT EXISTS srv TYPE 't' VERSION '1.0' \
         FOREIGN DATA WRAPPER fdw OPTIONS (host 'h', port '5432')",
    ) {
        Statement::CreateServer(server) => server,
        other => panic!("expected CREATE SERVER, got {other:?}"),
    };
    assert!(server.if_not_exists);
    assert_eq!(server.server_type.as_deref(), Some("t"));
    assert_eq!(server.version.as_deref(), Some("1.0"));
    assert!(server.foreign_data_wrapper.is_some());
    assert_eq!(server.options.len(), 2);
    roundtrip(
        "CREATE SERVER IF NOT EXISTS srv TYPE 't' VERSION '1.0' \
         FOREIGN DATA WRAPPER fdw OPTIONS (host 'h', port '5432')",
    );
}

#[test]
fn alter_server_options() {
    let server = match parse_one(
        "ALTER SERVER srv VERSION '2.0' OPTIONS (ADD host 'h', SET port '1', DROP dbname)",
    ) {
        Statement::AlterServer(server) => server,
        other => panic!("expected ALTER SERVER, got {other:?}"),
    };
    assert_eq!(server.options.len(), 3);
    assert_eq!(server.options[0].action, Some(AlterOptionAction::Add));
    assert_eq!(server.options[2].action, Some(AlterOptionAction::Drop));
    roundtrip("ALTER SERVER srv VERSION '2.0' OPTIONS (ADD host 'h', SET port '1', DROP dbname)");
}

#[test]
fn create_user_mapping_shape() {
    let mapping = match parse_one(
        "CREATE USER MAPPING IF NOT EXISTS FOR alice SERVER srv \
         OPTIONS (user 'u', password 'p')",
    ) {
        Statement::CreateUserMapping(mapping) => mapping,
        other => panic!("expected CREATE USER MAPPING, got {other:?}"),
    };
    assert!(mapping.if_not_exists);
    assert_eq!(mapping.user.as_str(), "alice");
    assert_eq!(mapping.server.as_str(), "srv");
    assert_eq!(mapping.options.len(), 2);
    roundtrip(
        "CREATE USER MAPPING IF NOT EXISTS FOR alice SERVER srv \
         OPTIONS (user 'u', password 'p')",
    );
}

#[test]
fn alter_user_mapping_shape() {
    let mapping =
        match parse_one("ALTER USER MAPPING FOR alice SERVER srv OPTIONS (SET password 'new')") {
            Statement::AlterUserMapping(mapping) => mapping,
            other => panic!("expected ALTER USER MAPPING, got {other:?}"),
        };
    assert_eq!(mapping.options.len(), 1);
    assert_eq!(mapping.options[0].action, Some(AlterOptionAction::Set));
    roundtrip("ALTER USER MAPPING FOR alice SERVER srv OPTIONS (SET password 'new')");
}

#[test]
fn drop_server_and_user_mapping() {
    let statement = parse_one("DROP SERVER IF EXISTS srv CASCADE");
    match statement {
        Statement::Drop(drop) => {
            assert_eq!(drop.object_type, DropObjectType::Server);
            assert_eq!(drop.names.len(), 1);
            assert!(drop.cascade);
        }
        other => panic!("expected DROP SERVER, got {other:?}"),
    }
    let statement = parse_one("DROP USER MAPPING IF EXISTS FOR alice SERVER srv");
    match statement {
        Statement::Drop(drop) => {
            assert_eq!(drop.object_type, DropObjectType::UserMapping);
            assert!(drop.user.is_some());
            assert!(drop.server.is_some());
        }
        other => panic!("expected DROP USER MAPPING, got {other:?}"),
    }
    roundtrip("DROP SERVER IF EXISTS srv CASCADE");
    roundtrip("DROP USER MAPPING IF EXISTS FOR alice SERVER srv");
}

#[test]
fn create_access_method() {
    let method = match parse_one("CREATE ACCESS METHOD am TYPE INDEX HANDLER am_handler") {
        Statement::CreateAccessMethod(method) => method,
        other => panic!("expected CREATE ACCESS METHOD, got {other:?}"),
    };
    assert_eq!(method.method_type, AccessMethodType::Index);
    assert_eq!(method.handler.parts.len(), 1);
    roundtrip("CREATE ACCESS METHOD am TYPE INDEX HANDLER am_handler");
    roundtrip("CREATE ACCESS METHOD am2 TYPE TABLE HANDLER h");
}

#[test]
fn create_collation_forms() {
    let collation = match parse_one(
        "CREATE COLLATION IF NOT EXISTS col (locale = 'en_US', deterministic = false)",
    ) {
        Statement::CreateCollation(collation) => collation,
        other => panic!("expected CREATE COLLATION, got {other:?}"),
    };
    assert!(collation.if_not_exists);
    assert_eq!(collation.options.len(), 2);
    let from = match parse_one("CREATE COLLATION col2 FROM col") {
        Statement::CreateCollation(collation) => collation,
        other => panic!("expected CREATE COLLATION, got {other:?}"),
    };
    assert!(from.from.is_some());
    roundtrip("CREATE COLLATION IF NOT EXISTS col (locale = 'en_US', deterministic = false)");
    roundtrip("CREATE COLLATION col2 FROM col");
}

#[test]
fn create_conversion() {
    let conversion =
        match parse_one("CREATE DEFAULT CONVERSION conv FOR 'UTF8' TO 'LATIN1' FROM myfunc") {
            Statement::CreateConversion(conversion) => conversion,
            other => panic!("expected CREATE CONVERSION, got {other:?}"),
        };
    assert!(conversion.default);
    assert_eq!(conversion.for_encoding, "UTF8");
    assert_eq!(conversion.to_encoding, "LATIN1");
    roundtrip("CREATE DEFAULT CONVERSION conv FOR 'UTF8' TO 'LATIN1' FROM myfunc");
    roundtrip("CREATE CONVERSION conv2 FOR 'UTF8' TO 'UTF8' FROM f");
}

#[test]
fn create_language() {
    let language = match parse_one(
        "CREATE OR REPLACE TRUSTED LANGUAGE plpgsql HANDLER h INLINE i VALIDATOR v",
    ) {
        Statement::CreateLanguage(language) => language,
        other => panic!("expected CREATE LANGUAGE, got {other:?}"),
    };
    assert!(language.or_replace);
    assert!(language.trusted);
    assert!(language.handler.is_some());
    assert!(language.inline.is_some());
    assert!(language.validator.is_some());
    roundtrip("CREATE OR REPLACE TRUSTED LANGUAGE plpgsql HANDLER h INLINE i VALIDATOR v");
}

#[test]
fn create_transform() {
    let transform = match parse_one(
        "CREATE OR REPLACE TRANSFORM FOR int LANGUAGE plpgsql \
         (FROM SQL WITH FUNCTION f(int), TO SQL WITH FUNCTION g)",
    ) {
        Statement::CreateTransform(transform) => transform,
        other => panic!("expected CREATE TRANSFORM, got {other:?}"),
    };
    assert!(transform.or_replace);
    assert!(transform.from_sql.is_some());
    assert!(transform.to_sql.is_some());
    roundtrip(
        "CREATE OR REPLACE TRANSFORM FOR int LANGUAGE plpgsql \
         (FROM SQL WITH FUNCTION f(int), TO SQL WITH FUNCTION g)",
    );
}

#[test]
fn create_event_trigger() {
    let trigger = match parse_one(
        "CREATE EVENT TRIGGER et ON ddl_command_start \
         WHEN TAG IN ('DROP TABLE', 'CREATE TABLE') EXECUTE FUNCTION et_fn()",
    ) {
        Statement::CreateEventTrigger(trigger) => trigger,
        other => panic!("expected CREATE EVENT TRIGGER, got {other:?}"),
    };
    assert_eq!(trigger.when_tags.len(), 2);
    roundtrip(
        "CREATE EVENT TRIGGER et ON ddl_command_start \
         WHEN TAG IN ('DROP TABLE', 'CREATE TABLE') EXECUTE FUNCTION et_fn()",
    );
}

#[test]
fn alter_event_trigger_actions() {
    roundtrip("ALTER EVENT TRIGGER et DISABLE");
    roundtrip("ALTER EVENT TRIGGER et ENABLE ALWAYS");
    roundtrip("ALTER EVENT TRIGGER et RENAME TO et2");
    match parse_one("ALTER EVENT TRIGGER et ENABLE REPLICA") {
        Statement::AlterEventTrigger(alter) => {
            assert_eq!(alter.action, AlterEventTriggerAction::EnableReplica);
        }
        other => panic!("expected ALTER EVENT TRIGGER, got {other:?}"),
    }
}

#[test]
fn alter_system_forms() {
    let set = match parse_one("ALTER SYSTEM SET work_mem TO '64MB'") {
        Statement::AlterSystem(alter) => alter,
        other => panic!("expected ALTER SYSTEM, got {other:?}"),
    };
    assert!(matches!(set.action, AlterSystemAction::Set { .. }));
    assert!(matches!(
        parse_one("ALTER SYSTEM RESET work_mem"),
        Statement::AlterSystem(AlterSystemStmt {
            action: AlterSystemAction::Reset(_),
            ..
        })
    ));
    assert!(matches!(
        parse_one("ALTER SYSTEM RESET ALL"),
        Statement::AlterSystem(AlterSystemStmt {
            action: AlterSystemAction::ResetAll,
            ..
        })
    ));
    roundtrip("ALTER SYSTEM SET work_mem TO '64MB'");
    roundtrip("ALTER SYSTEM RESET work_mem");
    roundtrip("ALTER SYSTEM RESET ALL");
}

#[test]
fn partition_of_in() {
    let create = match parse_one("CREATE TABLE child PARTITION OF parent FOR VALUES IN (1, 2)") {
        Statement::CreateTable(create) => create,
        other => panic!("expected CREATE TABLE, got {other:?}"),
    };
    let partition = create.partition_of.expect("partition of");
    assert!(matches!(partition.bound, PartitionBound::In(ref values) if values.len() == 2));
    roundtrip("CREATE TABLE child PARTITION OF parent FOR VALUES IN (1, 2)");
}

#[test]
fn partition_of_from_to_and_default() {
    roundtrip("CREATE TABLE child PARTITION OF parent FOR VALUES FROM (1) TO (10)");
    roundtrip("CREATE TABLE child PARTITION OF parent DEFAULT");
}

#[test]
fn partition_of_hash() {
    let create = match parse_one(
        "CREATE TABLE child PARTITION OF parent FOR VALUES WITH (MODULUS 4, REMAINDER 0)",
    ) {
        Statement::CreateTable(create) => create,
        other => panic!("expected CREATE TABLE, got {other:?}"),
    };
    assert!(matches!(
        create.partition_of.as_ref().map(|p| &p.bound),
        Some(PartitionBound::With { .. })
    ));
    roundtrip("CREATE TABLE child PARTITION OF parent FOR VALUES WITH (MODULUS 4, REMAINDER 0)");
}

#[test]
fn create_table_of_type() {
    let create = match parse_one("CREATE TABLE t OF mytype WITH (fillfactor = 70)") {
        Statement::CreateTable(create) => create,
        other => panic!("expected CREATE TABLE, got {other:?}"),
    };
    assert!(create.of_type.is_some());
    assert!(create.partition_of.is_none());
    assert!(create.columns.is_empty());
    roundtrip("CREATE TABLE t OF mytype WITH (fillfactor = 70)");
}

#[test]
fn alter_table_attach_and_detach_partition() {
    let alter = match parse_one(
        "ALTER TABLE parent ATTACH PARTITION child FOR VALUES IN (1), \
         DETACH PARTITION child2 CONCURRENTLY FINALIZE",
    ) {
        Statement::AlterTable(alter) => alter,
        other => panic!("expected ALTER TABLE, got {other:?}"),
    };
    assert!(matches!(
        alter.actions[0],
        AlterTableAction::AttachPartition { .. }
    ));
    match &alter.actions[1] {
        AlterTableAction::DetachPartition {
            concurrently,
            finalize,
            ..
        } => {
            assert!(*concurrently);
            assert!(*finalize);
        }
        other => panic!("expected DETACH PARTITION, got {other:?}"),
    }
    roundtrip(
        "ALTER TABLE parent ATTACH PARTITION child FOR VALUES IN (1), \
         DETACH PARTITION child2 CONCURRENTLY FINALIZE",
    );
}

#[test]
fn drop_new_object_kinds() {
    let statements = parse_sql(
        "DROP ACCESS METHOD am; DROP COLLATION col; DROP CONVERSION conv; \
         DROP LANGUAGE plpgsql; DROP TRANSFORM FOR int LANGUAGE plpgsql; \
         DROP EVENT TRIGGER et",
    )
    .expect("parse");
    let kinds: Vec<_> = statements
        .iter()
        .map(|statement| match statement {
            Statement::Drop(drop) => drop.object_type,
            other => panic!("expected DROP, got {other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            DropObjectType::AccessMethod,
            DropObjectType::Collation,
            DropObjectType::Conversion,
            DropObjectType::Language,
            DropObjectType::Transform,
            DropObjectType::EventTrigger,
        ]
    );
    for statement in &statements {
        assert!(roundtrip_ok(statement), "{statement:?}");
    }
}

#[test]
fn drop_transform_shape() {
    let drop = match parse_one("DROP TRANSFORM IF EXISTS FOR int LANGUAGE plpgsql") {
        Statement::Drop(drop) => drop,
        other => panic!("expected DROP, got {other:?}"),
    };
    assert!(drop.transform_type.is_some());
    assert!(drop.transform_language.is_some());
    roundtrip("DROP TRANSFORM IF EXISTS FOR int LANGUAGE plpgsql");
}

#[test]
fn ctas_with_using_storage_and_tablespace() {
    let create = match parse_one(
        "CREATE TABLE t USING heap WITH (fillfactor = 70) TABLESPACE ts AS SELECT 1",
    ) {
        Statement::CreateTableAs(create) => create,
        other => panic!("expected CREATE TABLE AS, got {other:?}"),
    };
    assert!(create.using.is_some());
    assert_eq!(create.storage_parameters.len(), 1);
    assert!(create.tablespace.is_some());
    roundtrip("CREATE TABLE t USING heap WITH (fillfactor = 70) TABLESPACE ts AS SELECT 1");
}

#[test]
fn ctas_columns_with_options() {
    roundtrip("CREATE TABLE t (a, b) USING heap AS SELECT 1, 2");
}

#[test]
fn create_table_default_cast_is_not_ctas() {
    let statement = parse_one("CREATE TABLE t (a int DEFAULT (SELECT 1 AS x))");
    assert!(
        matches!(statement, Statement::CreateTable(_)),
        "{statement:?}"
    );
    roundtrip("CREATE TABLE t (a int DEFAULT (SELECT 1 AS x))");
}

#[test]
fn all_new_forms_roundtrip() {
    for sql in [
        "CREATE SERVER srv FOREIGN DATA WRAPPER fdw",
        "ALTER SERVER srv OPTIONS (SET host 'h')",
        "CREATE USER MAPPING FOR alice SERVER srv",
        "ALTER USER MAPPING FOR alice SERVER srv OPTIONS (DROP host)",
        "CREATE ACCESS METHOD am TYPE TABLE HANDLER h",
        "CREATE COLLATION col (provider = icu)",
        "CREATE CONVERSION conv FOR 'UTF8' TO 'UTF8' FROM f",
        "CREATE LANGUAGE plpgsql",
        "CREATE TRANSFORM FOR int LANGUAGE sql (FROM SQL WITH FUNCTION f)",
        "CREATE EVENT TRIGGER et ON ddl_command_end EXECUTE FUNCTION f()",
        "ALTER EVENT TRIGGER et OWNER TO app",
        "ALTER SYSTEM SET x = 1",
        "CREATE TABLE child PARTITION OF parent FOR VALUES FROM (1) TO (2)",
        "CREATE TABLE t OF typ",
        "ALTER TABLE p DETACH PARTITION c",
        "DROP SERVER srv",
        "DROP USER MAPPING FOR alice SERVER srv",
        "DROP EVENT TRIGGER et",
    ] {
        roundtrip(sql);
    }
}

#[test]
fn malformed_create_server() {
    let error = parse_sql("CREATE SERVER s FOREIGN DATA WRAPPER").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_partition_bound() {
    let error = parse_sql("CREATE TABLE c PARTITION OF p FOR VALUES IN").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_alter_system() {
    let error = parse_sql("ALTER SYSTEM SET x").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_access_method() {
    let error = parse_sql("CREATE ACCESS METHOD am TYPE").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_transform() {
    let error = parse_sql("CREATE TRANSFORM FOR int LANGUAGE plpgsql (").expect_err("must fail");
    assert_eq!(error.near, "");
}
