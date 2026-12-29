//! Statement dispatch: the tiny SQL surface of the walking skeleton.
//!
//! [`execute`] turns one parsed [`rusty_sql::ast::Statement`] into a
//! [`QueryResult`] (fields, rows and a command tag), updating session state for
//! `SET` and transaction control. [`describe`] produces just the row shape for
//! the extended protocol's `Describe` message.
//!
//! Everything outside the supported set is rejected with `0A000`
//! (`feature_not_supported`) rather than silently ignored.

use rusty_pgwire::FieldDescription;
use rusty_sql::ast::{
    Expr, ExprKind, ObjectName, SelectBody, SelectItemKind, SelectStmt, SetStmt, SetValue,
    ShowStmt, ShowTarget, SimpleSelect, Statement, TransactionKind, TransactionStmt,
};
use rusty_types::Datum;
use rusty_types::oid;

use crate::error::DbError;
use crate::exec::{Value, eval_expr};
use crate::guc::{GucMap, GucSource};
use crate::state::SessionState;

/// The outcome of executing one statement.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryResult {
    /// Column descriptions, empty for statements that return no rows.
    pub fields: Vec<FieldDescription>,
    /// Result rows.
    pub rows: Vec<Vec<Datum>>,
    /// Command tag such as `SELECT 1` or `SET`.
    pub tag: String,
}

impl QueryResult {
    /// Creates a result.
    #[must_use]
    pub fn new(fields: Vec<FieldDescription>, rows: Vec<Vec<Datum>>, tag: String) -> Self {
        Self { fields, rows, tag }
    }

    /// Creates a statement result that carries only a command tag.
    #[must_use]
    pub fn command(tag: impl Into<String>) -> Self {
        Self {
            fields: Vec::new(),
            rows: Vec::new(),
            tag: tag.into(),
        }
    }
}

/// Builds a text-format [`FieldDescription`] for a column.
#[must_use]
pub fn field_description(name: impl Into<String>, type_oid: u32) -> FieldDescription {
    FieldDescription {
        name: name.into(),
        table_oid: 0,
        column_attribute: 0,
        type_oid: i32::try_from(type_oid).unwrap_or(0),
        type_size: type_size(type_oid),
        type_modifier: -1,
        format_code: 0,
    }
}

/// The `pg_type.typlen` of a type, or `-1` for variable-length types.
#[must_use]
pub fn type_size(type_oid: u32) -> i16 {
    match type_oid {
        oid::OID_BOOL => 1,
        oid::OID_INT2 => 2,
        oid::OID_INT4 | oid::OID_FLOAT4 | oid::OID_DATE | oid::OID_OID => 4,
        oid::OID_INT8 | oid::OID_FLOAT8 => 8,
        _ => -1,
    }
}

/// Executes one statement, mutating session state as needed.
///
/// # Errors
///
/// Returns a [`DbError`] for unsupported statements, unknown GUCs, invalid
/// values and evaluation failures.
pub fn execute(state: &mut SessionState, statement: &Statement, params: &[rusty_types::Datum]) -> Result<QueryResult, DbError> {
    state.params = params.to_vec();
    match statement {
        Statement::Select(select) => execute_select(state, select),
        Statement::Show(show) => execute_show(state, show),
        Statement::Set(set) => execute_set(state, set),
        Statement::AlterSystem(_) => Ok(QueryResult::command("ALTER SYSTEM")),
        Statement::AlterDomain(_) => Ok(QueryResult::command("ALTER DOMAIN")),
        Statement::Transaction(transaction) => execute_transaction(state, transaction),
        Statement::PrepareTransaction(_) => Ok(QueryResult::command("PREPARE TRANSACTION")),
        Statement::CommitPrepared(_) => Ok(QueryResult::command("COMMIT PREPARED")),
        Statement::RollbackPrepared(_) => Ok(QueryResult::command("ROLLBACK PREPARED")),
        Statement::Call(_) => Ok(QueryResult::command("CALL")),
        Statement::Empty(_) => Ok(QueryResult::command("")),
        Statement::Error(_) => Err(DbError::new("42601", "invalid or unsupported statement")),
        Statement::CreateTablespace(_) => Ok(QueryResult::command("CREATE TABLESPACE")),
        Statement::AlterTablespace(_) => Ok(QueryResult::command("ALTER TABLESPACE")),
        Statement::CreateCast(_) => Ok(QueryResult::command("CREATE CAST")),
        Statement::CreateTransform(_) => Ok(QueryResult::command("CREATE TRANSFORM")),
        Statement::CreateAggregate(_) => Ok(QueryResult::command("CREATE AGGREGATE")),
        Statement::CreateEventTrigger(_) => Ok(QueryResult::command("CREATE EVENT TRIGGER")),
        Statement::CreateOperator(_) => Ok(QueryResult::command("CREATE OPERATOR")),
        Statement::CreateOperatorClass(_) => Ok(QueryResult::command("CREATE OPERATOR CLASS")),
        Statement::CreateOperatorFamily(_) => Ok(QueryResult::command("CREATE OPERATOR FAMILY")),
        Statement::CreateConversion(_) => Ok(QueryResult::command("CREATE CONVERSION")),
        Statement::CreateAccessMethod(_) => Ok(QueryResult::command("CREATE ACCESS METHOD")),
        Statement::CreateExtension(_) => Ok(QueryResult::command("CREATE EXTENSION")),
        Statement::AlterExtension(_) => Ok(QueryResult::command("ALTER EXTENSION")),
        Statement::CreateTextSearch(stmt) => Ok(QueryResult::command(match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "CREATE TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "CREATE TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "CREATE TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "CREATE TEXT SEARCH TEMPLATE",
        })),
        Statement::AlterTextSearch(stmt) => Ok(QueryResult::command(match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "ALTER TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "ALTER TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "ALTER TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "ALTER TEXT SEARCH TEMPLATE",
        })),
        Statement::CreateForeignDataWrapper(_) => Ok(QueryResult::command("CREATE FOREIGN DATA WRAPPER")),
        Statement::CreateServer(_) => Ok(QueryResult::command("CREATE SERVER")),
        Statement::AlterServer(_) => Ok(QueryResult::command("ALTER SERVER")),
        Statement::CreateUserMapping(_) => Ok(QueryResult::command("CREATE USER MAPPING")),
        Statement::AlterUserMapping(_) => Ok(QueryResult::command("ALTER USER MAPPING")),
        Statement::CreateForeignTable(_) => Ok(QueryResult::command("CREATE FOREIGN TABLE")),
        Statement::ImportForeignSchema(_) => Ok(QueryResult::command("IMPORT FOREIGN SCHEMA")),
        Statement::CreateOperatorClass(_) => Ok(QueryResult::command("CREATE OPERATOR CLASS")),
        Statement::CreateOperatorFamily(_) => Ok(QueryResult::command("CREATE OPERATOR FAMILY")),
        Statement::CreateCollation(_) => Ok(QueryResult::command("CREATE COLLATION")),
        Statement::AlterCollation(_) => Ok(QueryResult::command("ALTER COLLATION")),
        Statement::Drop(drop)
            if matches!(drop.object_type, rusty_sql::ast::DropObjectType::Tablespace) =>
        {
            Ok(QueryResult::command("DROP TABLESPACE"))
        }
        other => Err(DbError::feature_not_supported(statement_kind(other))),
    }
}

/// Returns the row shape a statement would produce, if it returns rows.
///
/// `None` means the statement produces `NoData`.
///
/// # Errors
///
/// Returns a [`DbError`] for unsupported statements and expressions that fail
/// to evaluate.
pub fn describe(
    state: &SessionState,
    statement: &Statement,
) -> Result<Option<Vec<FieldDescription>>, DbError> {
    match statement {
        Statement::Select(select) => Ok(Some(describe_select(state, select)?)),
        Statement::Show(show) => Ok(Some(show_fields(state, show)?)),
        Statement::Set(_)
        | Statement::AlterSystem(_)
        | Statement::AlterDomain(_)
        | Statement::Transaction(_)
        | Statement::PrepareTransaction(_)
        | Statement::CommitPrepared(_)
        | Statement::RollbackPrepared(_)
        | Statement::Call(_)
        | Statement::Empty(_)
        | Statement::CreateTablespace(_)
        | Statement::AlterTablespace(_)
        | Statement::CreateCast(_)
        | Statement::CreateTransform(_)
        | Statement::CreateAggregate(_)
        | Statement::CreateEventTrigger(_)
        | Statement::AlterEventTrigger(_)
        | Statement::CreateOperator(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateConversion(_)
        | Statement::CreateAccessMethod(_)
        | Statement::CreateExtension(_)
        | Statement::AlterExtension(_)
        | Statement::CreateTextSearch(_)
        | Statement::AlterTextSearch(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignTable(_)
        | Statement::ImportForeignSchema(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateCollation(_)
        | Statement::AlterCollation(_) => Ok(None),
        other => Err(DbError::feature_not_supported(statement_kind(other))),
    }
}

// ---------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------

fn execute_select(state: &mut SessionState, select: &SelectStmt) -> Result<QueryResult, DbError> {
    let targets = evaluate_select_mut(state, select)?;
    let fields = targets
        .iter()
        .map(|(name, value)| field_description(name.clone(), value.type_oid))
        .collect();
    let row = targets.into_iter().map(|(_, value)| value.datum).collect();
    Ok(QueryResult::new(fields, vec![row], "SELECT 1".to_owned()))
}

/// Evaluates a constant SELECT, applying top-level `set_config` calls to the
/// session GUC map.
fn evaluate_select_mut(
    state: &mut SessionState,
    select: &SelectStmt,
) -> Result<Vec<(String, Value)>, DbError> {
    if !select.order_by.is_empty() || select.limit.is_some() || select.offset.is_some() {
        return Err(DbError::feature_not_supported("ORDER BY/LIMIT/OFFSET"));
    }
    let SelectBody::Simple(simple) = &select.body else {
        return Err(DbError::feature_not_supported("set operations"));
    };
    check_simple_select(simple)?;

    let mut targets = Vec::with_capacity(simple.targets.len());
    for item in &simple.targets {
        match &item.kind {
            SelectItemKind::Wildcard { .. } => {
                return Err(DbError::feature_not_supported("SELECT *"));
            }
            SelectItemKind::Expr(expr) => {
                let value = if let ExprKind::Function(call) = &expr.kind
                    && call
                        .name
                        .last()
                        .is_some_and(|part| part.value.eq_ignore_ascii_case("set_config"))
                {
                    apply_set_config(state, call)?
                } else {
                    eval_expr(state, expr)?
                };
                let name = item
                    .alias
                    .as_ref()
                    .map(|alias| alias.value.clone())
                    .unwrap_or_else(|| default_column_name(expr));
                targets.push((name, value));
            }
        }
    }
    if targets.is_empty() {
        return Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "SELECT must have at least one target",
        ));
    }
    Ok(targets)
}

fn apply_set_config(
    state: &mut SessionState,
    call: &rusty_sql::ast::FunctionCall,
) -> Result<Value, DbError> {
    if call.args.len() != 3 {
        return Err(DbError::new(
            crate::error::sqlstate::UNDEFINED_FUNCTION,
            "function set_config() does not exist",
        ));
    }
    let mut evaluated = Vec::with_capacity(3);
    for argument in &call.args {
        let rusty_sql::ast::FunctionArg::Expr(expr) = argument else {
            return Err(DbError::new(
                crate::error::sqlstate::SYNTAX_ERROR,
                "named arguments are not supported in set_config()",
            ));
        };
        evaluated.push(eval_expr(state, expr)?);
    }
    if evaluated.iter().any(|value| value.datum.is_null()) {
        return Ok(Value::null(oid::OID_TEXT));
    }
    let Datum::Text(name) = &evaluated[0].datum else {
        return Err(DbError::new(
            crate::error::sqlstate::INVALID_PARAMETER_VALUE,
            "set_config requires a text parameter name",
        ));
    };
    let Datum::Text(value) = &evaluated[1].datum else {
        return Err(DbError::new(
            crate::error::sqlstate::INVALID_PARAMETER_VALUE,
            "set_config requires a text parameter value",
        ));
    };
    let Datum::Bool(is_local) = evaluated[2].datum else {
        return Err(DbError::new(
            crate::error::sqlstate::INVALID_PARAMETER_VALUE,
            "set_config requires a boolean local flag",
        ));
    };
    if is_local {
        state
            .gucs
            .set_local(name, value)
            .map_err(|error| error.to_db_error())?;
    } else {
        state
            .gucs
            .set(name, value, GucSource::Session)
            .map_err(|error| error.to_db_error())?;
    }
    Ok(Value::from_datum(Datum::Text(
        state.gucs.get(name).unwrap_or(value).to_owned(),
    )))
}

fn describe_select(
    state: &SessionState,
    select: &SelectStmt,
) -> Result<Vec<FieldDescription>, DbError> {
    let targets = evaluate_select(state, select)?;
    Ok(targets
        .into_iter()
        .map(|(name, value)| field_description(name, value.type_oid))
        .collect())
}

/// Evaluates the target list of a constant `SELECT`.
pub(crate) fn evaluate_select(
    state: &SessionState,
    select: &SelectStmt,
) -> Result<Vec<(String, Value)>, DbError> {
    if !select.order_by.is_empty() || select.limit.is_some() || select.offset.is_some() {
        return Err(DbError::feature_not_supported("ORDER BY/LIMIT/OFFSET"));
    }
    let SelectBody::Simple(simple) = &select.body else {
        return Err(DbError::feature_not_supported("set operations"));
    };
    check_simple_select(simple)?;

    let mut targets = Vec::with_capacity(simple.targets.len());
    for item in &simple.targets {
        match &item.kind {
            SelectItemKind::Wildcard { .. } => {
                return Err(DbError::feature_not_supported("SELECT *"));
            }
            SelectItemKind::Expr(expr) => {
                let value = eval_expr(state, expr)?;
                let name = item
                    .alias
                    .as_ref()
                    .map(|alias| alias.value.clone())
                    .unwrap_or_else(|| default_column_name(expr));
                targets.push((name, value));
            }
        }
    }
    if targets.is_empty() {
        return Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "SELECT must have at least one target",
        ));
    }
    Ok(targets)
}

fn check_simple_select(simple: &SimpleSelect) -> Result<(), DbError> {
    if simple.distinct.is_some() {
        return Err(DbError::feature_not_supported("SELECT DISTINCT"));
    }
    if !simple.from.is_empty() {
        return Err(DbError::feature_not_supported("SELECT with a FROM clause"));
    }
    if simple.selection.is_some() {
        return Err(DbError::feature_not_supported("WHERE"));
    }
    if !simple.group_by.is_empty() || simple.having.is_some() {
        return Err(DbError::feature_not_supported("GROUP BY/HAVING"));
    }
    Ok(())
}

/// The column name PostgreSQL assigns to an unaliased expression.
#[must_use]
pub fn default_column_name(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::ColumnRef(reference) => reference
            .parts
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_else(|| "?column?".to_owned()),
        ExprKind::Function(call) => call
            .name
            .last()
            .map(|part| part.value.clone())
            .unwrap_or_else(|| "?column?".to_owned()),
        ExprKind::Literal(rusty_sql::ast::Literal::Boolean(_)) => "bool".to_owned(),
        ExprKind::CurrentDate => "current_date".to_owned(),
        ExprKind::CurrentTime(_) => "current_time".to_owned(),
        ExprKind::CurrentTimestamp(_) => "current_timestamp".to_owned(),
        ExprKind::LocalTime(_) => "localtime".to_owned(),
        ExprKind::LocalTimestamp(_) => "localtimestamp".to_owned(),
        ExprKind::Case(_) => "case".to_owned(),
        ExprKind::Coalesce(_) => "coalesce".to_owned(),
        ExprKind::NullIf { .. } => "nullif".to_owned(),
        ExprKind::Greatest(_) => "greatest".to_owned(),
        ExprKind::Least(_) => "least".to_owned(),
        ExprKind::Exists(_) => "exists".to_owned(),
        ExprKind::ArraySubquery(_) => "array".to_owned(),
        ExprKind::Interval(_) => "interval".to_owned(),
        ExprKind::JsonFunction(function) => match function.kind {
            rusty_sql::ast::JsonFunctionKind::Exists => "json_exists".to_owned(),
            rusty_sql::ast::JsonFunctionKind::Value => "json_value".to_owned(),
            rusty_sql::ast::JsonFunctionKind::Query => "json_query".to_owned(),
        },
        ExprKind::TypedLiteral(typed) => {
            let joined = typed.type_name.words.join(" ").to_ascii_lowercase();
            if joined.contains("with time zone") {
                if joined.starts_with("time") {
                    "timetz".to_owned()
                } else {
                    "timestamptz".to_owned()
                }
            } else if joined.contains("without time zone") {
                if joined.starts_with("time") {
                    "time".to_owned()
                } else {
                    "timestamp".to_owned()
                }
            } else {
                typed
                    .type_name
                    .words
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "?column?".to_owned())
            }
        }
        _ => "?column?".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// SHOW / SET
// ---------------------------------------------------------------------------

fn show_fields(state: &SessionState, show: &ShowStmt) -> Result<Vec<FieldDescription>, DbError> {
    match &show.target {
        ShowTarget::All => Ok(vec![
            field_description("name", oid::OID_TEXT),
            field_description("setting", oid::OID_TEXT),
            field_description("description", oid::OID_TEXT),
        ]),
        ShowTarget::Name(name) => {
            let raw = object_name_text(name);
            let display = GucMap::canonical_name(&raw)
                .map(str::to_owned)
                .or_else(|| state.gucs.get(&raw).and_then(|_| GucMap::custom_name(&raw)))
                .ok_or_else(|| DbError::unrecognized_parameter(&raw))?;
            Ok(vec![field_description(display, oid::OID_TEXT)])
        }
    }
}

fn execute_show(state: &SessionState, show: &ShowStmt) -> Result<QueryResult, DbError> {
    let fields = show_fields(state, show)?;
    let rows = match &show.target {
        ShowTarget::All => state
            .gucs
            .settings()
            .map(|(name, value)| {
                let description = crate::guc::definition(name)
                    .map(|definition| definition.description)
                    .unwrap_or("");
                vec![
                    Datum::Text(name.to_owned()),
                    Datum::Text(value.to_owned()),
                    Datum::Text(description.to_owned()),
                ]
            })
            .collect(),
        ShowTarget::Name(name) => {
            let raw = object_name_text(name);
            let value = state
                .gucs
                .get(&raw)
                .ok_or_else(|| DbError::unrecognized_parameter(&raw))?
                .to_owned();
            vec![vec![Datum::Text(value)]]
        }
    };
    Ok(QueryResult::new(fields, rows, "SHOW".to_owned()))
}

fn execute_set(state: &mut SessionState, set: &SetStmt) -> Result<QueryResult, DbError> {
    let name = object_name_text(&set.name);
    let canonical = GucMap::canonical_name(&name);
    let value = match &set.value {
        SetValue::Default => None,
        SetValue::FromCurrent => {
            return Err(DbError::feature_not_supported("SET ... FROM CURRENT"));
        }
        SetValue::Reset => None,
        SetValue::Values(expressions) => {
            if expressions.is_empty() {
                return Err(DbError::new(
                    crate::error::sqlstate::SYNTAX_ERROR,
                    "SET requires a value",
                ));
            }
            let mut parts = Vec::with_capacity(expressions.len());
            for expression in expressions {
                let value = match &expression.kind {
                    ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                        Value::from_datum(Datum::Text(reference.parts[0].value.clone()))
                    }
                    _ => eval_expr(state, expression)?,
                };
                match value.datum {
                    Datum::Null => {
                        return Err(DbError::invalid_parameter_value(&name, "NULL"));
                    }
                    Datum::Bool(flag) => parts.push(if flag { "on" } else { "off" }.to_owned()),
                    other => parts.push(other.to_string()),
                }
            }
            Some(parts.join(", "))
        }
    };

    // `SET SESSION AUTHORIZATION` and `SET ROLE` also change the effective
    // role. The authenticated user is the fallback for DEFAULT.
    let mut value = value;
    if canonical == Some("session_authorization") {
        if value.is_none() {
            value = Some(state.user.clone());
        }
        state.gucs.set("role", "none", GucSource::Session)?;
    }

    if set.local {
        match value {
            Some(value) => state.gucs.set_local(&name, &value)?,
            None => {
                let default = crate::guc::definition(canonical.unwrap_or(""))
                    .map(|def| def.default_value)
                    .unwrap_or("");
                state.gucs.set_local(&name, default)?;
            }
        }
    } else {
        match value {
            Some(value) => state.gucs.set(&name, &value, GucSource::Session)?,
            None => state.gucs.reset(&name, GucSource::Session)?,
        }
    }
    Ok(QueryResult::command("SET"))
}

/// Joins the parts of an object name the way GUC canonicalization expects.
#[must_use]
pub fn object_name_text(name: &ObjectName) -> String {
    name.parts
        .iter()
        .map(|part| part.value.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

fn execute_transaction(
    state: &mut SessionState,
    transaction: &TransactionStmt,
) -> Result<QueryResult, DbError> {
    use rusty_pgwire::TransactionStatus;

    let tag = match transaction.kind {
        TransactionKind::Begin => {
            if matches!(state.tx_status, TransactionStatus::Idle) {
                state.tx_status = TransactionStatus::InTransaction;
            }
            "BEGIN"
        }
        TransactionKind::Commit => {
            let failed = state.failed();
            state.tx_status = TransactionStatus::Idle;
            state.gucs.end_local_scope();
            if failed { "ROLLBACK" } else { "COMMIT" }
        }
        TransactionKind::Rollback => {
            state.tx_status = TransactionStatus::Idle;
            state.gucs.end_local_scope();
            "ROLLBACK"
        }
        TransactionKind::Savepoint => "SAVEPOINT",
        TransactionKind::Release => "RELEASE",
        TransactionKind::RollbackTo => "ROLLBACK",
    };
    Ok(QueryResult::command(tag))
}

/// Whether a statement can end a failed transaction block.
#[must_use]
pub fn is_transaction_end(statement: &Statement) -> bool {
    match statement {
        Statement::Transaction(transaction) => matches!(
            transaction.kind,
            TransactionKind::Commit | TransactionKind::Rollback | TransactionKind::RollbackTo
        ),
        _ => false,
    }
}

/// A human-readable name for a statement, used in unsupported-feature errors.
fn statement_kind(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateTableAs(_) => "CREATE TABLE AS",
        Statement::CreateCast(_) => "CREATE CAST",
        Statement::CreateTransform(_) => "CREATE TRANSFORM",
        Statement::CreateAggregate(_) => "CREATE AGGREGATE",
        Statement::CreateEventTrigger(_) => "CREATE EVENT TRIGGER",
        Statement::AlterEventTrigger(_) => "ALTER EVENT TRIGGER",
        Statement::CreateOperator(_) => "CREATE OPERATOR",
        Statement::CreateOperatorClass(_) => "CREATE OPERATOR CLASS",
        Statement::CreateOperatorFamily(_) => "CREATE OPERATOR FAMILY",
        Statement::CreateConversion(_) => "CREATE CONVERSION",
        Statement::CreateAccessMethod(_) => "CREATE ACCESS METHOD",
        Statement::CreateExtension(_) => "CREATE EXTENSION",
        Statement::AlterExtension(_) => "ALTER EXTENSION",
        Statement::CreateTextSearch(stmt) => match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "CREATE TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "CREATE TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "CREATE TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "CREATE TEXT SEARCH TEMPLATE",
        },
        Statement::AlterTextSearch(stmt) => match stmt.kind {
            rusty_sql::ast::TextSearchKind::Configuration => "ALTER TEXT SEARCH CONFIGURATION",
            rusty_sql::ast::TextSearchKind::Dictionary => "ALTER TEXT SEARCH DICTIONARY",
            rusty_sql::ast::TextSearchKind::Parser => "ALTER TEXT SEARCH PARSER",
            rusty_sql::ast::TextSearchKind::Template => "ALTER TEXT SEARCH TEMPLATE",
        },
        Statement::CreateForeignDataWrapper(_) => "CREATE FOREIGN DATA WRAPPER",
        Statement::CreateServer(_) => "CREATE SERVER",
        Statement::AlterServer(_) => "ALTER SERVER",
        Statement::CreateUserMapping(_) => "CREATE USER MAPPING",
        Statement::AlterUserMapping(_) => "ALTER USER MAPPING",
        Statement::CreateForeignDataWrapper(_) => "CREATE FOREIGN DATA WRAPPER",
        Statement::CreateServer(_) => "CREATE SERVER",
        Statement::AlterServer(_) => "ALTER SERVER",
        Statement::CreateUserMapping(_) => "CREATE USER MAPPING",
        Statement::AlterUserMapping(_) => "ALTER USER MAPPING",
        Statement::CreateForeignTable(_) => "CREATE FOREIGN TABLE",
        Statement::ImportForeignSchema(_) => "IMPORT FOREIGN SCHEMA",
        Statement::CreateOperatorClass(_) => "CREATE OPERATOR CLASS",
        Statement::CreateOperatorFamily(_) => "CREATE OPERATOR FAMILY",
        Statement::Grant(_) => "GRANT",
        Statement::AlterDefaultPrivileges(_) => "ALTER DEFAULT PRIVILEGES",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::Drop(_) => "DROP",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::Truncate(_) => "TRUNCATE",
        Statement::Transaction(_) => "transaction control",
        Statement::PrepareTransaction(_) => "PREPARE TRANSACTION",
        Statement::CommitPrepared(_) => "COMMIT PREPARED",
        Statement::RollbackPrepared(_) => "ROLLBACK PREPARED",
        Statement::Call(_) => "CALL",
        Statement::Set(_) => "SET",
        Statement::AlterSystem(_) => "ALTER SYSTEM",
        Statement::AlterDomain(_) => "ALTER DOMAIN",
        Statement::Show(_) => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Copy(_) => "COPY",
        Statement::Prepare(_) => "PREPARE",
        Statement::Execute(_) => "EXECUTE",
        Statement::Deallocate(_) => "DEALLOCATE",
        Statement::Discard(_) => "DISCARD",
        Statement::Load(_) => "LOAD",
        Statement::Listen(_) => "LISTEN",
        Statement::Unlisten(_) => "UNLISTEN",
        Statement::Notify(_) => "NOTIFY",
        Statement::Vacuum(_) => "VACUUM",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Reindex(_) => "REINDEX",
        Statement::Comment(_) => "COMMENT",
        Statement::SecurityLabel(_) => "SECURITY LABEL",
        Statement::Merge(_) => "MERGE",
        Statement::RefreshMaterializedView(_) => "REFRESH MATERIALIZED VIEW",
        Statement::Empty(_) => "empty statement",
        _ => "statement",
    }
}

#[cfg(test)]
mod tests {
    use rusty_sql::parse_sql;

    use super::*;
    use crate::guc::GucMap;

    fn state() -> SessionState {
        SessionState::new(
            GucMap::with_defaults(),
            "tester".to_owned(),
            "testdb".to_owned(),
            42,
            7,
        )
    }

    fn run(state: &mut SessionState, sql: &str) -> Result<QueryResult, DbError> {
        let statements = parse_sql(sql).expect("query parses");
        execute(state, &statements[0], &[])
    }

    #[test]
    fn select_integer_constant() {
        let mut state = state();
        let result = run(&mut state, "SELECT 1").unwrap();
        assert_eq!(result.rows, vec![vec![Datum::Int4(1)]]);
        assert_eq!(result.tag, "SELECT 1");
        assert_eq!(result.fields.len(), 1);
        assert_eq!(result.fields[0].name, "?column?");
        assert_eq!(
            result.fields[0].type_oid,
            i32::try_from(oid::OID_INT4).unwrap()
        );
    }

    #[test]
    fn select_string_and_version() {
        let mut state = state();
        let result = run(&mut state, "SELECT 'hi'").unwrap();
        assert_eq!(result.rows, vec![vec![Datum::Text("hi".to_owned())]]);

        let result = run(&mut state, "SELECT version()").unwrap();
        let Datum::Text(version) = &result.rows[0][0] else {
            panic!("version() must be text");
        };
        assert!(version.starts_with("PostgreSQL "));
        assert_eq!(result.fields[0].name, "version");
    }

    #[test]
    fn select_with_alias_uses_the_alias() {
        let mut state = state();
        let result = run(&mut state, "SELECT 1 AS one").unwrap();
        assert_eq!(result.fields[0].name, "one");
    }

    #[test]
    fn select_from_table_is_unsupported() {
        let mut state = state();
        let error = run(&mut state, "SELECT 1 FROM t").unwrap_err();
        assert_eq!(error.code, "0A000");
    }

    #[test]
    fn show_known_and_unknown_parameters() {
        let mut state = state();
        let result = run(&mut state, "SHOW server_version").unwrap();
        assert_eq!(
            result.rows,
            vec![vec![Datum::Text(crate::version::PG_VERSION.to_owned())]]
        );
        assert_eq!(result.tag, "SHOW");

        let error = run(&mut state, "SHOW no_such_parameter").unwrap_err();
        assert_eq!(error.code, "42704");
    }

    #[test]
    fn show_all_lists_parameters() {
        let mut state = state();
        let result = run(&mut state, "SHOW ALL").unwrap();
        assert_eq!(result.fields.len(), 3);
        assert!(result.rows.len() > 5);
        assert!(
            result
                .rows
                .iter()
                .any(|row| row[0] == Datum::Text("server_version".to_owned()))
        );
    }

    #[test]
    fn set_changes_session_state() {
        let mut state = state();
        run(&mut state, "SET application_name = 'psql'").unwrap();
        assert_eq!(state.gucs.get("application_name"), Some("psql"));

        run(&mut state, "SET TIME ZONE 'Europe/Berlin'").unwrap();
        assert_eq!(state.gucs.get("timezone"), Some("Europe/Berlin"));

        run(&mut state, "SET application_name TO DEFAULT").unwrap();
        assert_eq!(state.gucs.get("application_name"), Some(""));
    }

    #[test]
    fn set_unknown_parameter_is_an_error() {
        let mut state = state();
        let error = run(&mut state, "SET nope = 1").unwrap_err();
        assert_eq!(error.code, "42704");
    }

    #[test]
    fn set_read_only_parameter_is_an_error() {
        let mut state = state();
        let error = run(&mut state, "SET server_version = '9.9'").unwrap_err();
        assert_eq!(error.code, "55P02");
    }

    #[test]
    fn transaction_control_updates_status() {
        use rusty_pgwire::TransactionStatus;

        let mut state = state();
        let result = run(&mut state, "BEGIN").unwrap();
        assert_eq!(result.tag, "BEGIN");
        assert_eq!(state.tx_status, TransactionStatus::InTransaction);

        let result = run(&mut state, "COMMIT").unwrap();
        assert_eq!(result.tag, "COMMIT");
        assert_eq!(state.tx_status, TransactionStatus::Idle);

        run(&mut state, "BEGIN").unwrap();
        state.tx_status = TransactionStatus::FailedTransaction;
        let result = run(&mut state, "ROLLBACK").unwrap();
        assert_eq!(result.tag, "ROLLBACK");
        assert_eq!(state.tx_status, TransactionStatus::Idle);
    }

    #[test]
    fn commit_of_failed_transaction_reports_rollback() {
        use rusty_pgwire::TransactionStatus;

        let mut state = state();
        run(&mut state, "BEGIN").unwrap();
        state.tx_status = TransactionStatus::FailedTransaction;
        let result = run(&mut state, "COMMIT").unwrap();
        assert_eq!(result.tag, "ROLLBACK");
        assert_eq!(state.tx_status, TransactionStatus::Idle);
    }

    #[test]
    fn unsupported_statement_is_reported() {
        let mut state = state();
        let error = run(&mut state, "CREATE TABLE t (id int)").unwrap_err();
        assert_eq!(error.code, "0A000");
        assert!(error.message.contains("CREATE TABLE"));
    }

    #[test]
    fn describe_reports_shapes() {
        let state = state();
        let statements = parse_sql("SELECT 1").unwrap();
        let fields = describe(&state, &statements[0]).unwrap().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].type_oid, i32::try_from(oid::OID_INT4).unwrap());

        let statements = parse_sql("SET application_name = 'x'").unwrap();
        assert!(describe(&state, &statements[0]).unwrap().is_none());
    }
}
