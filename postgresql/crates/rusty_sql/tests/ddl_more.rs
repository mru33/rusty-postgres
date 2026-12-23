//! Tests for the remaining utility and DDL statements.

use rusty_sql::ast::*;
use rusty_sql::{deparse_statement, parse_sql, parse_sql_recover, roundtrip_ok};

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
fn create_publication_table_list_and_options() {
    let publication = match parse_one(
        "CREATE PUBLICATION pub FOR TABLE a, b WITH (publish = 'insert, update')",
    ) {
        Statement::CreatePublication(publication) => publication,
        other => panic!("expected CREATE PUBLICATION, got {other:?}"),
    };
    match &publication.target {
        Some(PublicationTarget::Tables(tables)) => assert_eq!(tables.len(), 2),
        other => panic!("expected table target, got {other:?}"),
    }
    assert_eq!(publication.options.len(), 1);
    roundtrip("CREATE PUBLICATION pub FOR TABLE a, b WITH (publish = 'insert, update')");
}

#[test]
fn create_publication_all_tables_and_schema() {
    let all = match parse_one("CREATE PUBLICATION allp FOR ALL TABLES") {
        Statement::CreatePublication(publication) => publication,
        other => panic!("expected CREATE PUBLICATION, got {other:?}"),
    };
    assert_eq!(all.target, Some(PublicationTarget::AllTables));
    let schema = match parse_one("CREATE PUBLICATION sp FOR TABLES IN SCHEMA s1, s2") {
        Statement::CreatePublication(publication) => publication,
        other => panic!("expected CREATE PUBLICATION, got {other:?}"),
    };
    assert!(matches!(
        schema.target,
        Some(PublicationTarget::TablesInSchema(ref names)) if names.len() == 2
    ));
    roundtrip("CREATE PUBLICATION allp FOR ALL TABLES");
    roundtrip("CREATE PUBLICATION sp FOR TABLES IN SCHEMA s1, s2");
}

#[test]
fn alter_publication_actions() {
    roundtrip("ALTER PUBLICATION pub ADD TABLE c, d");
    roundtrip("ALTER PUBLICATION pub SET (publish = 'insert')");
    roundtrip("ALTER PUBLICATION pub RENAME TO pub2");
    roundtrip("ALTER PUBLICATION pub ADD TABLES IN SCHEMA s");
    match parse_one("ALTER PUBLICATION pub DROP TABLE c") {
        Statement::AlterPublication(alter) => {
            assert!(matches!(
                alter.action,
                AlterPublicationAction::DropTables(_)
            ));
        }
        other => panic!("expected ALTER PUBLICATION, got {other:?}"),
    }
}

#[test]
fn drop_publication_and_subscription() {
    match parse_one("DROP PUBLICATION pub") {
        Statement::Drop(drop) => assert_eq!(drop.object_type, DropObjectType::Publication),
        other => panic!("expected DROP, got {other:?}"),
    }
    match parse_one("DROP SUBSCRIPTION sub") {
        Statement::Drop(drop) => assert_eq!(drop.object_type, DropObjectType::Subscription),
        other => panic!("expected DROP, got {other:?}"),
    }
    roundtrip("DROP PUBLICATION pub");
    roundtrip("DROP SUBSCRIPTION sub");
}

#[test]
fn create_subscription_with_options() {
    let subscription = match parse_one(
        "CREATE SUBSCRIPTION sub CONNECTION 'host=localhost' PUBLICATION p1, p2 \
         WITH (connect = false)",
    ) {
        Statement::CreateSubscription(subscription) => subscription,
        other => panic!("expected CREATE SUBSCRIPTION, got {other:?}"),
    };
    assert_eq!(subscription.publications.len(), 2);
    assert_eq!(subscription.options.len(), 1);
    roundtrip(
        "CREATE SUBSCRIPTION sub CONNECTION 'host=localhost' PUBLICATION p1, p2 \
         WITH (connect = false)",
    );
}

#[test]
fn alter_subscription_actions() {
    roundtrip("ALTER SUBSCRIPTION sub SET PUBLICATION p3");
    roundtrip("ALTER SUBSCRIPTION sub DISABLE");
    roundtrip("ALTER SUBSCRIPTION sub RENAME TO sub2");
    match parse_one("ALTER SUBSCRIPTION sub ENABLE") {
        Statement::AlterSubscription(alter) => {
            assert_eq!(alter.action, AlterSubscriptionAction::Enable);
        }
        other => panic!("expected ALTER SUBSCRIPTION, got {other:?}"),
    }
}

#[test]
fn create_aggregate_modern_and_legacy() {
    let modern = match parse_one(
        "CREATE AGGREGATE myagg (int, text) (SFUNC = f, STYPE = int, INITCOND = '0')",
    ) {
        Statement::CreateAggregate(aggregate) => aggregate,
        other => panic!("expected CREATE AGGREGATE, got {other:?}"),
    };
    assert!(!modern.legacy);
    assert_eq!(modern.args.len(), 2);
    assert_eq!(modern.options.len(), 3);
    let legacy = match parse_one("CREATE AGGREGATE oldagg (BASETYPE = int, SFUNC = f, STYPE = int)")
    {
        Statement::CreateAggregate(aggregate) => aggregate,
        other => panic!("expected CREATE AGGREGATE, got {other:?}"),
    };
    assert!(legacy.legacy);
    assert!(legacy.args.is_empty());
    roundtrip("CREATE AGGREGATE myagg (int, text) (SFUNC = f, STYPE = int, INITCOND = '0')");
    roundtrip("CREATE AGGREGATE oldagg (BASETYPE = int, SFUNC = f, STYPE = int)");
}

#[test]
fn create_text_search_objects() {
    roundtrip("CREATE TEXT SEARCH CONFIGURATION cfg (PARSER = pg_catalog.default)");
    roundtrip("CREATE TEXT SEARCH DICTIONARY dict (TEMPLATE = simple, STOPWORDS = 'english')");
    roundtrip("CREATE TEXT SEARCH PARSER prs (START = f, GETTOKEN = g, LEXTYPES = h)");
    roundtrip("CREATE TEXT SEARCH TEMPLATE tmpl (LEXIZE = f)");
    let configuration = match parse_one("CREATE TEXT SEARCH CONFIGURATION cfg (PARSER = simple)") {
        Statement::CreateTextSearch(create) => create,
        other => panic!("expected CREATE TEXT SEARCH, got {other:?}"),
    };
    assert_eq!(configuration.kind, TextSearchKind::Configuration);
}

#[test]
fn alter_text_search_actions() {
    roundtrip(
        "ALTER TEXT SEARCH CONFIGURATION cfg ADD MAPPING FOR word, asciiword \
         WITH simple, english_stem",
    );
    roundtrip("ALTER TEXT SEARCH DICTIONARY dict (STOPWORDS = 'english')");
    roundtrip("ALTER TEXT SEARCH CONFIGURATION cfg DROP MAPPING IF EXISTS FOR word");
    roundtrip("ALTER TEXT SEARCH CONFIGURATION cfg RENAME TO cfg2");
    match parse_one("ALTER TEXT SEARCH CONFIGURATION cfg ALTER MAPPING FOR word WITH simple") {
        Statement::AlterTextSearch(alter) => assert!(matches!(
            alter.action,
            TextSearchAction::AlterMapping { .. }
        )),
        other => panic!("expected ALTER TEXT SEARCH, got {other:?}"),
    }
}

#[test]
fn create_statistics_forms() {
    let statistics = match parse_one(
        "CREATE STATISTICS IF NOT EXISTS st (ndistinct, dependencies) ON a, b FROM t",
    ) {
        Statement::CreateStatistics(statistics) => statistics,
        other => panic!("expected CREATE STATISTICS, got {other:?}"),
    };
    assert!(statistics.if_not_exists);
    assert!(statistics.name.is_some());
    assert_eq!(statistics.kinds.len(), 2);
    assert_eq!(statistics.columns.len(), 2);
    roundtrip("CREATE STATISTICS IF NOT EXISTS st (ndistinct, dependencies) ON a, b FROM t");
    roundtrip("CREATE STATISTICS ON (a + b), c FROM t");
}

#[test]
fn create_cast_methods() {
    let cast = match parse_one("CREATE CAST (int AS text) WITH FUNCTION int4out(int) AS ASSIGNMENT")
    {
        Statement::CreateCast(cast) => cast,
        other => panic!("expected CREATE CAST, got {other:?}"),
    };
    assert!(matches!(cast.method, CastMethod::Function { .. }));
    assert_eq!(cast.context, Some(CastContext::Assignment));
    roundtrip("CREATE CAST (int AS text) WITH FUNCTION int4out(int) AS ASSIGNMENT");
    roundtrip("CREATE CAST (text AS int) WITHOUT FUNCTION");
    roundtrip("CREATE CAST (int AS bigint) WITH INOUT AS IMPLICIT");
}

#[test]
fn create_operator_options() {
    let operator = match parse_one(
        "CREATE OPERATOR === (FUNCTION = eq, LEFTARG = int, RIGHTARG = int, COMMUTATOR = ===)",
    ) {
        Statement::CreateOperator(operator) => operator,
        other => panic!("expected CREATE OPERATOR, got {other:?}"),
    };
    assert_eq!(operator.name, "===");
    assert_eq!(operator.options.len(), 4);
    roundtrip(
        "CREATE OPERATOR === (FUNCTION = eq, LEFTARG = int, RIGHTARG = int, COMMUTATOR = ===)",
    );
}

#[test]
fn create_operator_family_and_class() {
    roundtrip("CREATE OPERATOR FAMILY int4_fam USING btree");
    let class = match parse_one(
        "CREATE OPERATOR CLASS int4_ops DEFAULT FOR TYPE int USING btree \
         FAMILY int4_family AS OPERATOR 1 < (int, int) FOR SEARCH, \
         FUNCTION 1 (int, int) int4_cmp, STORAGE int",
    ) {
        Statement::CreateOperatorClass(class) => class,
        other => panic!("expected CREATE OPERATOR CLASS, got {other:?}"),
    };
    assert!(class.default);
    assert_eq!(class.items.len(), 3);
    assert!(matches!(class.items[2], OperatorClassItem::Storage(_)));
    roundtrip(
        "CREATE OPERATOR CLASS int4_ops DEFAULT FOR TYPE int USING btree \
         FAMILY int4_family AS OPERATOR 1 < (int, int) FOR SEARCH, \
         FUNCTION 1 (int, int) int4_cmp, STORAGE int",
    );
}

#[test]
fn create_policy_all_clauses() {
    let policy = match parse_one(
        "CREATE POLICY p ON t AS RESTRICTIVE FOR SELECT TO alice, bob \
         USING (a > 0) WITH CHECK (b > 0)",
    ) {
        Statement::CreatePolicy(policy) => policy,
        other => panic!("expected CREATE POLICY, got {other:?}"),
    };
    assert_eq!(policy.permissive, Some(false));
    assert_eq!(policy.command, Some(PolicyCommand::Select));
    assert_eq!(policy.roles.len(), 2);
    assert!(policy.using.is_some());
    assert!(policy.with_check.is_some());
    roundtrip(
        "CREATE POLICY p ON t AS RESTRICTIVE FOR SELECT TO alice, bob \
         USING (a > 0) WITH CHECK (b > 0)",
    );
}

#[test]
fn alter_policy_fields() {
    let policy = match parse_one("ALTER POLICY p ON t RENAME TO q TO alice USING (a > 1)") {
        Statement::AlterPolicy(policy) => policy,
        other => panic!("expected ALTER POLICY, got {other:?}"),
    };
    assert!(policy.new_name.is_some());
    assert_eq!(policy.roles.as_ref().map(Vec::len), Some(1));
    assert!(policy.using.is_some());
    roundtrip("ALTER POLICY p ON t RENAME TO q TO alice USING (a > 1)");
}

#[test]
fn security_label_forms() {
    let label = match parse_one("SECURITY LABEL FOR selinux ON TABLE t IS 'x'") {
        Statement::SecurityLabel(label) => label,
        other => panic!("expected SECURITY LABEL, got {other:?}"),
    };
    assert_eq!(label.provider.as_ref().map(Ident::as_str), Some("selinux"));
    assert_eq!(label.object_type, "TABLE");
    assert_eq!(label.label.as_deref(), Some("x"));
    roundtrip("SECURITY LABEL FOR selinux ON TABLE t IS 'x'");
    roundtrip("SECURITY LABEL ON COLUMN t.a IS NULL");
}

#[test]
fn import_foreign_schema_forms() {
    let import = match parse_one(
        "IMPORT FOREIGN SCHEMA remote LIMIT TO (t1, t2) FROM SERVER srv INTO local \
         OPTIONS (table_name 'x')",
    ) {
        Statement::ImportForeignSchema(import) => import,
        other => panic!("expected IMPORT FOREIGN SCHEMA, got {other:?}"),
    };
    assert!(matches!(import.list, ImportList::LimitTo(ref names) if names.len() == 2));
    assert_eq!(import.options.len(), 1);
    roundtrip(
        "IMPORT FOREIGN SCHEMA remote LIMIT TO (t1, t2) FROM SERVER srv INTO local \
         OPTIONS (table_name 'x')",
    );
    roundtrip("IMPORT FOREIGN SCHEMA remote EXCEPT (t1) FROM SERVER srv INTO local");
}

#[test]
fn create_foreign_table() {
    let table = match parse_one(
        "CREATE FOREIGN TABLE ft (a int, b text) SERVER srv \
         OPTIONS (schema_name 'public')",
    ) {
        Statement::CreateForeignTable(table) => table,
        other => panic!("expected CREATE FOREIGN TABLE, got {other:?}"),
    };
    assert_eq!(table.columns.len(), 2);
    assert_eq!(table.options.len(), 1);
    roundtrip(
        "CREATE FOREIGN TABLE ft (a int, b text) SERVER srv \
         OPTIONS (schema_name 'public')",
    );
}

#[test]
fn alter_type_actions() {
    roundtrip("ALTER TYPE mood ADD VALUE IF NOT EXISTS 'meh' BEFORE 'ok'");
    roundtrip("ALTER TYPE pair ALTER ATTRIBUTE x TYPE int");
    roundtrip("ALTER TYPE mood RENAME TO mood2");
    roundtrip("ALTER TYPE mood RENAME ATTRIBUTE a TO b");
}

#[test]
fn alter_role_actions() {
    roundtrip("ALTER ROLE app LOGIN PASSWORD 'x'");
    roundtrip("ALTER ROLE app RENAME TO app2");
    let role = match parse_one("ALTER ROLE app SET search_path TO public, app") {
        Statement::AlterRole(role) => role,
        other => panic!("expected ALTER ROLE, got {other:?}"),
    };
    assert!(matches!(role.action, AlterRoleAction::Set { .. }));
    roundtrip("ALTER ROLE app SET search_path TO public, app");
    roundtrip("ALTER ROLE app RESET search_path");
}

#[test]
fn alter_database_actions() {
    roundtrip("ALTER DATABASE db RENAME TO db2");
    roundtrip("ALTER DATABASE db SET timezone TO 'UTC'");
    roundtrip("ALTER DATABASE db CONNECTION LIMIT 5");
    roundtrip("ALTER DATABASE db REFRESH COLLATION VERSION");
}

#[test]
fn alter_schema_actions() {
    roundtrip("ALTER SCHEMA s RENAME TO s2");
    roundtrip("ALTER SCHEMA s OWNER TO app");
}

#[test]
fn recovery_survives_new_statement_errors() {
    let result = parse_sql_recover("CREATE PUBLICATION p FOR TABLE ; SELECT 1");
    assert!(!result.diagnostics.is_empty());
    assert!(
        result
            .statements
            .iter()
            .any(|statement| matches!(statement, Statement::Select(_))),
        "{result:?}"
    );
}

#[test]
fn create_publication_without_target_or_options() {
    let publication = match parse_one("CREATE PUBLICATION p") {
        Statement::CreatePublication(publication) => publication,
        other => panic!("expected CREATE PUBLICATION, got {other:?}"),
    };
    assert!(publication.target.is_none());
    assert!(publication.options.is_empty());
    roundtrip("CREATE PUBLICATION p");
}

#[test]
fn alter_publication_owner() {
    match parse_one("ALTER PUBLICATION p OWNER TO app") {
        Statement::AlterPublication(alter) => {
            assert!(matches!(alter.action, AlterPublicationAction::OwnerTo(_)));
        }
        other => panic!("expected ALTER PUBLICATION, got {other:?}"),
    }
    roundtrip("ALTER PUBLICATION p OWNER TO app");
}

#[test]
fn subscription_option_value_kinds() {
    let subscription = match parse_one(
        "CREATE SUBSCRIPTION s CONNECTION 'c' PUBLICATION p \
         WITH (slot_name = NONE, retry = 5, enabled = true)",
    ) {
        Statement::CreateSubscription(subscription) => subscription,
        other => panic!("expected CREATE SUBSCRIPTION, got {other:?}"),
    };
    assert_eq!(subscription.options.len(), 3);
    roundtrip(
        "CREATE SUBSCRIPTION s CONNECTION 'c' PUBLICATION p \
         WITH (slot_name = NONE, retry = 5, enabled = true)",
    );
}

#[test]
fn aggregate_option_with_operator_value() {
    let aggregate = match parse_one("CREATE AGGREGATE a (int) (SFUNC = f, STYPE = int, SORTOP = <)")
    {
        Statement::CreateAggregate(aggregate) => aggregate,
        other => panic!("expected CREATE AGGREGATE, got {other:?}"),
    };
    assert_eq!(aggregate.options[2].value.as_deref(), Some("<"));
    roundtrip("CREATE AGGREGATE a (int) (SFUNC = f, STYPE = int, SORTOP = <)");
}

#[test]
fn text_search_alter_owner_and_schema() {
    roundtrip("ALTER TEXT SEARCH CONFIGURATION cfg OWNER TO app");
    roundtrip("ALTER TEXT SEARCH DICTIONARY dict SET SCHEMA s2");
}

#[test]
fn create_statistics_without_name_or_kinds() {
    let statistics = match parse_one("CREATE STATISTICS ON a FROM t") {
        Statement::CreateStatistics(statistics) => statistics,
        other => panic!("expected CREATE STATISTICS, got {other:?}"),
    };
    assert!(statistics.name.is_none());
    assert!(statistics.kinds.is_empty());
    roundtrip("CREATE STATISTICS ON a FROM t");
}

#[test]
fn cast_without_argument_types() {
    let cast = match parse_one("CREATE CAST (int AS text) WITH FUNCTION f") {
        Statement::CreateCast(cast) => cast,
        other => panic!("expected CREATE CAST, got {other:?}"),
    };
    assert!(matches!(
        cast.method,
        CastMethod::Function { args: None, .. }
    ));
    roundtrip("CREATE CAST (int AS text) WITH FUNCTION f");
}

#[test]
fn operator_class_order_by_purpose() {
    roundtrip(
        "CREATE OPERATOR CLASS c FOR TYPE int USING btree \
         AS OPERATOR 2 <= (int, int) FOR ORDER BY int4_ops",
    );
}

#[test]
fn policy_with_no_optional_clauses() {
    let policy = match parse_one("CREATE POLICY p ON t") {
        Statement::CreatePolicy(policy) => policy,
        other => panic!("expected CREATE POLICY, got {other:?}"),
    };
    assert!(policy.permissive.is_none());
    assert!(policy.command.is_none());
    assert!(policy.roles.is_empty());
    roundtrip("CREATE POLICY p ON t");
}

#[test]
fn security_label_on_index() {
    let label = match parse_one("SECURITY LABEL ON INDEX idx IS 'x'") {
        Statement::SecurityLabel(label) => label,
        other => panic!("expected SECURITY LABEL, got {other:?}"),
    };
    assert_eq!(label.object_type, "INDEX");
    roundtrip("SECURITY LABEL ON INDEX idx IS 'x'");
}

#[test]
fn import_foreign_schema_all_tables() {
    let import = match parse_one("IMPORT FOREIGN SCHEMA r FROM SERVER s INTO l") {
        Statement::ImportForeignSchema(import) => import,
        other => panic!("expected IMPORT FOREIGN SCHEMA, got {other:?}"),
    };
    assert_eq!(import.list, ImportList::All);
    roundtrip("IMPORT FOREIGN SCHEMA r FROM SERVER s INTO l");
}

#[test]
fn alter_database_reset_and_alter_role_nologin() {
    roundtrip("ALTER DATABASE db RESET timezone");
    roundtrip("ALTER ROLE app NOLOGIN");
}

#[test]
fn malformed_publication_missing_target() {
    let error = parse_sql("CREATE PUBLICATION p FOR").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_subscription_missing_conninfo() {
    let error = parse_sql("CREATE SUBSCRIPTION s CONNECTION").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_cast_missing_as() {
    let error = parse_sql("CREATE CAST (int) WITH FUNCTION f").expect_err("must fail");
    assert_eq!(error.near, ")");
}

#[test]
fn malformed_import_missing_server_name() {
    let error = parse_sql("IMPORT FOREIGN SCHEMA r FROM SERVER").expect_err("must fail");
    assert_eq!(error.near, "");
}
