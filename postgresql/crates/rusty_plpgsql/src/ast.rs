//! The PL/pgSQL syntax tree produced by the block parser.

use rusty_sql::ast::Expr;
use rusty_sql::span::Span;

/// A `[<<label>>] [DECLARE ...] BEGIN ... [EXCEPTION ...] END [label]` block.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Block {
    /// Optional block label.
    pub label: Option<String>,
    /// Variables declared in this block.
    pub declarations: Vec<Declaration>,
    /// Statements of the block body.
    pub body: Vec<Stmt>,
    /// `EXCEPTION` handlers, in source order.
    pub handlers: Vec<ExceptionHandler>,
    /// Source span of the block.
    pub span: Span,
}

/// One variable declaration in a `DECLARE` section.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Declaration {
    /// Variable name.
    pub name: String,
    /// Declared type.
    pub kind: DeclType,
    /// Whether the variable carries `NOT NULL`.
    pub not_null: bool,
    /// Whether the variable is declared `CONSTANT`.
    pub constant: bool,
    /// Initial value expression (`:=`, `=`, `DEFAULT`).
    pub default: Option<Expr>,
    /// `ALIAS FOR` target, if the declaration is an alias.
    pub alias: Option<AliasTarget>,
    /// Source span.
    pub span: Span,
}

/// The type of a declared variable.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DeclType {
    /// A SQL type written by name, kept as source text.
    Named(String),
    /// `relation.column%TYPE`.
    TypeOf {
        /// Relation name.
        relation: String,
        /// Column name.
        column: String,
    },
    /// `relation%ROWTYPE`.
    RowType {
        /// Relation name.
        relation: String,
    },
    /// `record`.
    Record,
    /// `refcursor`.
    RefCursor,
    /// A bound cursor declared as `name CURSOR [(params)] FOR query`.
    Cursor {
        /// Cursor parameters.
        params: Vec<CursorParam>,
        /// Query executed when the cursor is opened.
        query: Query,
        /// `SCROLL`/`NO SCROLL`, when written.
        scroll: Option<bool>,
    },
}

/// One parameter of a bound cursor declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorParam {
    /// Parameter name.
    pub name: String,
    /// Parameter type OID.
    pub type_oid: u32,
}

/// What an `ALIAS FOR` declaration points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AliasTarget {
    /// A positional function parameter such as `$1`.
    Param(u32),
    /// Another variable.
    Variable(String),
}

/// An `EXCEPTION WHEN ... THEN ...` handler.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExceptionHandler {
    /// Conditions matched by the handler, combined with `OR`.
    pub conditions: Vec<Condition>,
    /// Handler statements.
    pub body: Vec<Stmt>,
    /// Source span.
    pub span: Span,
}

/// One condition of an exception handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Condition {
    /// `OTHERS`.
    Others,
    /// A named condition such as `division_by_zero`.
    Name(String),
    /// `SQLSTATE 'code'`.
    SqlState(String),
}

/// A PL/pgSQL statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stmt {
    /// `target := expression;`
    Assignment {
        /// Assignment target.
        target: Target,
        /// New value.
        value: Expr,
        /// Source span.
        span: Span,
    },
    /// An embedded SQL statement.
    Sql(SqlStmt),
    /// `PERFORM query;`
    Perform {
        /// The query text, without the leading `SELECT`.
        sql: String,
        /// Source span.
        span: Span,
    },
    /// `IF ... THEN ... [ELSIF ...] [ELSE ...] END IF;`
    If {
        /// `WHEN`-style branches; the first is the `IF` condition.
        branches: Vec<(Expr, Vec<Stmt>)>,
        /// Optional `ELSE` body.
        else_body: Option<Vec<Stmt>>,
        /// Source span.
        span: Span,
    },
    /// A `CASE` statement.
    Case {
        /// Operand of the simple form.
        operand: Option<Expr>,
        /// `WHEN ... THEN ...` branches.
        whens: Vec<(Expr, Vec<Stmt>)>,
        /// Optional `ELSE` body.
        else_body: Option<Vec<Stmt>>,
        /// Source span.
        span: Span,
    },
    /// A bare `LOOP ... END LOOP;`.
    Loop {
        /// Optional label.
        label: Option<String>,
        /// Loop body.
        body: Vec<Stmt>,
        /// Source span.
        span: Span,
    },
    /// `WHILE condition LOOP ... END LOOP;`
    While {
        /// Optional label.
        label: Option<String>,
        /// Loop condition.
        condition: Expr,
        /// Loop body.
        body: Vec<Stmt>,
        /// Source span.
        span: Span,
    },
    /// `FOR variable IN lower..upper [BY step] LOOP ... END LOOP;`
    ForRange {
        /// Optional label.
        label: Option<String>,
        /// Loop variable.
        var: String,
        /// Whether `REVERSE` was written.
        reverse: bool,
        /// Lower bound.
        lower: Expr,
        /// Upper bound.
        upper: Expr,
        /// Optional `BY` step.
        step: Option<Expr>,
        /// Loop body.
        body: Vec<Stmt>,
        /// Source span.
        span: Span,
    },
    /// `FOR variable IN query LOOP ... END LOOP;`
    ForQuery {
        /// Optional label.
        label: Option<String>,
        /// Loop variable.
        var: String,
        /// The iterated query.
        query: Query,
        /// Loop body.
        body: Vec<Stmt>,
        /// Source span.
        span: Span,
    },
    /// `FOREACH variable [SLICE n] IN ARRAY expression LOOP ... END LOOP;`
    ForEach {
        /// Optional label.
        label: Option<String>,
        /// Loop variable.
        var: String,
        /// Optional `SLICE` expression.
        slice: Option<Expr>,
        /// The array expression.
        array: Expr,
        /// Loop body.
        body: Vec<Stmt>,
        /// Source span.
        span: Span,
    },
    /// `EXIT [label] [WHEN condition];`
    Exit {
        /// Target label.
        label: Option<String>,
        /// Optional guard.
        when: Option<Expr>,
        /// Source span.
        span: Span,
    },
    /// `CONTINUE [label] [WHEN condition];`
    Continue {
        /// Target label.
        label: Option<String>,
        /// Optional guard.
        when: Option<Expr>,
        /// Source span.
        span: Span,
    },
    /// `RETURN [expression];`
    Return {
        /// Optional result.
        value: Option<Expr>,
        /// Source span.
        span: Span,
    },
    /// `RETURN NEXT [expression];`
    ReturnNext {
        /// Optional row value.
        value: Option<Expr>,
        /// Source span.
        span: Span,
    },
    /// `RETURN QUERY query;`
    ReturnQuery {
        /// The query to append.
        query: Query,
        /// Source span.
        span: Span,
    },
    /// `RAISE ...;`
    Raise {
        /// Message level.
        level: RaiseLevel,
        /// Format string expression; `None` re-raises the active error.
        message: Option<Expr>,
        /// Format arguments.
        args: Vec<Expr>,
        /// `USING` options.
        options: Vec<RaiseOption>,
        /// Source span.
        span: Span,
    },
    /// `EXECUTE expression [INTO [STRICT] targets] [USING expressions];`
    Execute {
        /// SQL text expression.
        sql: Expr,
        /// Optional `INTO` targets.
        into: Option<IntoClause>,
        /// Whether `INTO STRICT` was written.
        strict: bool,
        /// `USING` arguments.
        using: Vec<Expr>,
        /// Source span.
        span: Span,
    },
    /// `GET DIAGNOSTICS ...;`
    GetDiagnostics {
        /// `target = item` pairs.
        items: Vec<(Target, DiagnosticItem)>,
        /// Whether `STACKED` was written.
        stacked: bool,
        /// Source span.
        span: Span,
    },
    /// `OPEN cursor [[NO] SCROLL] [FOR query];`
    Open {
        /// Cursor name or variable.
        cursor: String,
        /// `SCROLL`/`NO SCROLL`, when written.
        scroll: Option<bool>,
        /// Optional query bound to the cursor.
        query: Option<Query>,
        /// Arguments for a bound cursor, `OPEN c(arg, ...)`.
        args: Vec<Expr>,
        /// Source span.
        span: Span,
    },
    /// `MOVE ... cursor;`
    Move {
        /// Cursor name or variable.
        cursor: String,
        /// Move direction.
        direction: FetchDirection,
        /// Source span.
        span: Span,
    },
    /// `FETCH ... cursor INTO targets;`
    Fetch {
        /// Cursor name or variable.
        cursor: String,
        /// Fetch direction.
        direction: FetchDirection,
        /// Optional `INTO` targets.
        into: Option<IntoClause>,
        /// Source span.
        span: Span,
    },
    /// `CLOSE cursor;`
    Close {
        /// Cursor name or variable.
        cursor: String,
        /// Source span.
        span: Span,
    },
    /// `NULL;`
    Null {
        /// Source span.
        span: Span,
    },
    /// `CALL routine(args);`
    Call {
        /// The callee expression: a name or a function call with arguments.
        callee: Expr,
        /// Source span.
        span: Span,
    },
    /// `ASSERT condition [, message];`
    Assert {
        /// Condition that must evaluate to true.
        condition: Expr,
        /// Optional message expression.
        message: Option<Expr>,
        /// Source span.
        span: Span,
    },
    /// `COMMIT;` or `ROLLBACK;`, rejected while a function is running.
    Transaction {
        /// Which command.
        kind: TransactionKind,
        /// Source span.
        span: Span,
    },
    /// A nested block.
    Block(Block),
}

/// An embedded SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SqlStmt {
    /// SQL text, with `SELECT ... INTO ...` rewritten to a plain query.
    pub sql: String,
    /// `INTO` targets of a `SELECT ... INTO`.
    pub into: Option<IntoClause>,
    /// Whether `INTO STRICT` was written.
    pub strict: bool,
    /// Output column names derived from the select list.
    pub columns: Vec<String>,
    /// Source span.
    pub span: Span,
}

/// The target list of `INTO`, `FETCH ... INTO` or `EXECUTE ... INTO`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IntoClause {
    /// One target per result column.
    pub targets: Vec<Target>,
}

/// A writable location: a variable or a field of a record variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// A plain variable.
    Var(String),
    /// `variable.field`.
    Field(String, String),
}

impl Target {
    /// Returns the base variable name.
    pub fn variable(&self) -> &str {
        match self {
            Self::Var(name) | Self::Field(name, _) => name,
        }
    }
}

/// A query used by `FOR ... IN`, `RETURN QUERY` or `OPEN`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Query {
    /// Static SQL text with output column names.
    Static {
        /// SQL text.
        sql: String,
        /// Output column names.
        columns: Vec<String>,
    },
    /// `EXECUTE expression [USING ...]`.
    Dynamic {
        /// SQL text expression.
        sql: Expr,
        /// `USING` arguments.
        using: Vec<Expr>,
    },
}

/// Severity of a `RAISE` statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RaiseLevel {
    /// `DEBUG`.
    Debug,
    /// `LOG`.
    Log,
    /// `INFO`.
    Info,
    /// `NOTICE`.
    Notice,
    /// `WARNING`.
    Warning,
    /// `EXCEPTION`.
    Exception,
}

/// One `USING` option of `RAISE`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RaiseOption {
    /// Option name.
    pub kind: RaiseOptionKind,
    /// Option value expression.
    pub value: Expr,
}

/// Names accepted in `RAISE ... USING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RaiseOptionKind {
    /// `ERRCODE`.
    Errcode,
    /// `MESSAGE`.
    Message,
    /// `DETAIL`.
    Detail,
    /// `HINT`.
    Hint,
    /// `COLUMN`.
    Column,
    /// `CONSTRAINT`.
    Constraint,
    /// `TABLE`.
    Table,
    /// `SCHEMA`.
    Schema,
    /// `DATATYPE`.
    Datatype,
}

/// An item readable with `GET DIAGNOSTICS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticItem {
    /// `ROW_COUNT`.
    RowCount,
    /// `RESULT_OID`.
    ResultOid,
    /// `PG_ROUTINE_OID`.
    PgRoutineOid,
    /// `PG_NODE_OID`.
    PgNodeOid,
    /// `RETURNED_SQLSTATE`.
    ReturnedSqlstate,
    /// `COLUMN_NAME`.
    ColumnName,
    /// `CONSTRAINT_NAME`.
    ConstraintName,
    /// `PG_DATATYPE_NAME`.
    PgDatatypeName,
    /// `MESSAGE_TEXT`.
    MessageText,
    /// `TABLE_NAME`.
    TableName,
    /// `SCHEMA_NAME`.
    SchemaName,
    /// `PG_EXCEPTION_DETAIL`.
    PgExceptionDetail,
    /// `PG_EXCEPTION_HINT`.
    PgExceptionHint,
    /// `PG_EXCEPTION_CONTEXT`.
    PgExceptionContext,
    /// `PG_CONTEXT`.
    PgContext,
}

impl DiagnosticItem {
    /// Returns the PostgreSQL spelling of the item.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RowCount => "ROW_COUNT",
            Self::ResultOid => "RESULT_OID",
            Self::PgRoutineOid => "PG_ROUTINE_OID",
            Self::PgNodeOid => "PG_NODE_OID",
            Self::ReturnedSqlstate => "RETURNED_SQLSTATE",
            Self::ColumnName => "COLUMN_NAME",
            Self::ConstraintName => "CONSTRAINT_NAME",
            Self::PgDatatypeName => "PG_DATATYPE_NAME",
            Self::MessageText => "MESSAGE_TEXT",
            Self::TableName => "TABLE_NAME",
            Self::SchemaName => "SCHEMA_NAME",
            Self::PgExceptionDetail => "PG_EXCEPTION_DETAIL",
            Self::PgExceptionHint => "PG_EXCEPTION_HINT",
            Self::PgExceptionContext => "PG_EXCEPTION_CONTEXT",
            Self::PgContext => "PG_CONTEXT",
        }
    }

    /// Returns whether the item is readable with `GET CURRENT DIAGNOSTICS`.
    #[must_use]
    pub fn is_current(self) -> bool {
        matches!(
            self,
            Self::RowCount
                | Self::ResultOid
                | Self::PgRoutineOid
                | Self::PgNodeOid
                | Self::PgContext
        )
    }
}

/// Direction of a `FETCH`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FetchDirection {
    /// `NEXT`, the default.
    Next,
    /// `PRIOR`.
    Prior,
    /// `FIRST`.
    First,
    /// `LAST`.
    Last,
    /// `ABSOLUTE expression`.
    Absolute(Expr),
    /// `RELATIVE expression`.
    Relative(Expr),
    /// `FORWARD expression`.
    Forward(Expr),
    /// `BACKWARD expression`.
    Backward(Expr),
    /// `ALL`.
    All,
    /// `BACKWARD ALL`.
    BackwardAll,
}

/// Transaction commands that PL/pgSQL code inside a function may not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransactionKind {
    /// `COMMIT`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
}
