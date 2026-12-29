//! The raw parse tree produced by the parser.
//!
//! This tree is deliberately close to PostgreSQL's pre-analysis tree: it is a
//! *syntax* tree only. Type names are kept as raw words, literals keep their
//! source spelling, and nothing has been resolved against a catalog. Every
//! node carries the [`Span`] it was parsed from.

use crate::span::Span;

/// An identifier together with whether it was quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// The identifier text: lower-cased for unquoted identifiers, verbatim for
    /// quoted ones.
    pub value: String,
    /// Whether the identifier was written with double quotes.
    pub quoted: bool,
    /// Source span of the identifier.
    pub span: Span,
}

impl Ident {
    /// Returns the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }
}

/// A possibly schema-qualified object name such as `app.users`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectName {
    /// Dot-separated name parts, at least one.
    pub parts: Vec<Ident>,
    /// Source span covering the whole name.
    pub span: Span,
}

impl ObjectName {
    /// Returns the last (object) part of the name.
    #[must_use]
    pub fn last(&self) -> Option<&Ident> {
        self.parts.last()
    }
}

/// A relation alias, optionally with a column alias list.
#[derive(Debug, Clone, PartialEq)]
pub struct Alias {
    /// The alias name.
    pub name: Ident,
    /// Optional parenthesized column aliases.
    pub columns: Vec<Ident>,
    /// Optional declared type of each column alias, aligned with
    /// [`Alias::columns`].
    ///
    /// A `FROM` function alias may carry a column definition list such as
    /// `AS t(a int, b text)`; entries are `None` when no type was written.
    pub column_types: Vec<Option<TypeName>>,
    /// Source span of the alias.
    pub span: Span,
}

/// A raw type name such as `int`, `numeric(10,2)`, `timestamp with time zone`
/// or `text[]`.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeName {
    /// Type words in source order, lower-cased (for example
    /// `["timestamp", "with", "time", "zone"]`).
    pub words: Vec<String>,
    /// Parenthesized type modifiers such as the `10, 2` in `numeric(10,2)`.
    pub modifiers: Vec<Expr>,
    /// One entry per `[]`/`[n]` array dimension; `None` means an empty bound.
    pub array_dims: Vec<Option<Expr>>,
    /// Source span of the type name.
    pub span: Span,
}

/// A complete SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// A `SELECT` (including set operations).
    Select(SelectStmt),
    /// An `INSERT`.
    Insert(InsertStmt),
    /// An `UPDATE`.
    Update(UpdateStmt),
    /// A `DELETE`.
    Delete(DeleteStmt),
    /// A `MERGE`.
    Merge(MergeStmt),
    /// A `CREATE TABLE`.
    CreateTable(CreateTableStmt),
    /// A `CREATE TABLE ... AS SELECT`.
    CreateTableAs(CreateTableAsStmt),
    /// A `CREATE MATERIALIZED VIEW`.
    CreateMaterializedView(CreateMaterializedViewStmt),

    /// A `REFRESH MATERIALIZED VIEW`.
    RefreshMaterializedView(RefreshMaterializedViewStmt),
    /// A `CREATE EXTENSION`.
    CreateExtension(CreateExtensionStmt),
    /// An `ALTER EXTENSION`.
    AlterExtension(AlterExtensionStmt),
    /// A `CREATE INDEX`.
    CreateIndex(CreateIndexStmt),
    /// A `DROP` of one or more objects.
    Drop(DropStmt),
    /// An `ALTER TABLE`.
    AlterTable(AlterTableStmt),
    /// A `TRUNCATE`.
    Truncate(TruncateStmt),
    /// A `LOCK TABLE`.
    Lock(LockStmt),
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT` or `RELEASE`.
    Transaction(TransactionStmt),
    /// A `SET` of a run-time parameter.
    Set(SetStmt),
    /// A `SHOW`.
    Show(ShowStmt),
    /// An `EXPLAIN`, optionally wrapping another statement.
    Explain(ExplainStmt),
    /// A `COPY`.
    Copy(CopyStmt),
    /// A `PREPARE`.
    Prepare(PrepareStmt),
    /// A `PREPARE TRANSACTION 'gid'`.
    PrepareTransaction(TwoPhaseStmt),
    /// A `COMMIT PREPARED 'gid'`.
    CommitPrepared(TwoPhaseStmt),
    /// A `ROLLBACK PREPARED 'gid'`.
    RollbackPrepared(TwoPhaseStmt),
    /// An `EXECUTE`.
    Execute(ExecuteStmt),
    /// A `DEALLOCATE`.
    Deallocate(DeallocateStmt),
    /// A `DISCARD`.
    Discard(DiscardStmt),
    /// A `LOAD`.
    Load(LoadStmt),
    /// A `LISTEN`.
    Listen(ListenStmt),
    /// An `UNLISTEN`.
    Unlisten(UnlistenStmt),
    /// A `NOTIFY`.
    Notify(NotifyStmt),
    /// A `VACUUM`.
    Vacuum(VacuumStmt),
    /// An `ANALYZE`.
    Analyze(AnalyzeStmt),
    /// A `CLUSTER`.
    Cluster(ClusterStmt),
    /// A `REINDEX`.
    Reindex(ReindexStmt),
    /// A `CREATE SEQUENCE`.
    CreateSequence(CreateSequenceStmt),
    /// A `CREATE VIEW`.
    CreateView(CreateViewStmt),
    /// A `CREATE SCHEMA`.
    CreateSchema(CreateSchemaStmt),
    /// A `CREATE ROLE`.
    CreateRole(CreateRoleStmt),
    /// A `GRANT` or `REVOKE`.
    Grant(GrantStmt),
    /// An `ALTER DEFAULT PRIVILEGES`.
    AlterDefaultPrivileges(AlterDefaultPrivilegesStmt),
    /// A `CREATE DOMAIN`.
    CreateDomain(CreateDomainStmt),
    /// A `CREATE TYPE ... AS ENUM`.
    CreateType(CreateTypeStmt),
    /// A `CREATE FUNCTION`.
    CreateFunction(CreateFunctionStmt),
    /// A `CREATE TRIGGER`.
    CreateTrigger(CreateTriggerStmt),
    /// An `ALTER SEQUENCE`.
    AlterSequence(AlterSequenceStmt),
    /// A `CREATE PUBLICATION`.
    CreatePublication(CreatePublicationStmt),
    /// An `ALTER PUBLICATION`.
    AlterPublication(AlterPublicationStmt),
    /// A `CREATE SUBSCRIPTION`.
    CreateSubscription(CreateSubscriptionStmt),
    /// An `ALTER SUBSCRIPTION`.
    AlterSubscription(AlterSubscriptionStmt),
    /// A `CREATE AGGREGATE`.
    CreateAggregate(CreateAggregateStmt),
    /// A `CREATE TEXT SEARCH ...`.
    CreateTextSearch(CreateTextSearchStmt),
    /// An `ALTER TEXT SEARCH ...`.
    AlterTextSearch(AlterTextSearchStmt),
    /// A `CREATE STATISTICS`.
    CreateStatistics(CreateStatisticsStmt),
    /// An `ALTER STATISTICS`.
    AlterStatistics(AlterStatisticsStmt),
    /// A `CREATE CAST`.
    CreateCast(CreateCastStmt),
    /// A `CREATE OPERATOR`.
    CreateOperator(CreateOperatorStmt),
    /// A `CREATE OPERATOR CLASS`.
    CreateOperatorClass(CreateOperatorClassStmt),
    /// A `CREATE OPERATOR FAMILY`.
    CreateOperatorFamily(CreateOperatorFamilyStmt),
    /// A `CREATE POLICY`.
    CreatePolicy(CreatePolicyStmt),
    /// An `ALTER POLICY`.
    AlterPolicy(AlterPolicyStmt),
    /// A `SECURITY LABEL ON`.
    SecurityLabel(SecurityLabelStmt),
    /// An `IMPORT FOREIGN SCHEMA`.
    ImportForeignSchema(ImportForeignSchemaStmt),
    /// A `CREATE FOREIGN TABLE`.
    CreateForeignTable(CreateForeignTableStmt),
    /// An `ALTER TYPE`.
    AlterType(AlterTypeStmt),
    /// An `ALTER DOMAIN`.
    AlterDomain(AlterDomainStmt),
    /// An `ALTER ROLE`.
    AlterRole(AlterRoleStmt),
    /// An `ALTER DATABASE`.
    AlterDatabase(AlterDatabaseStmt),
    /// An `ALTER SCHEMA`.
    AlterSchema(AlterSchemaStmt),
    /// A `CREATE SERVER`.
    CreateServer(CreateServerStmt),
    /// An `ALTER SERVER`.
    AlterServer(AlterServerStmt),
    /// A `CREATE USER MAPPING`.
    CreateUserMapping(CreateUserMappingStmt),
    /// An `ALTER USER MAPPING`.
    AlterUserMapping(AlterUserMappingStmt),
    /// A `CREATE ACCESS METHOD`.
    CreateAccessMethod(CreateAccessMethodStmt),
    /// A `CREATE COLLATION`.
    CreateCollation(CreateCollationStmt),
    /// An `ALTER COLLATION`.
    AlterCollation(AlterCollationStmt),
    /// A `CREATE CONVERSION`.
    CreateConversion(CreateConversionStmt),
    /// A `CREATE LANGUAGE`.
    CreateLanguage(CreateLanguageStmt),
    /// A `CREATE TRANSFORM`.
    CreateTransform(CreateTransformStmt),
    /// A `CREATE EVENT TRIGGER`.
    CreateEventTrigger(CreateEventTriggerStmt),
    /// An `ALTER EVENT TRIGGER`.
    AlterEventTrigger(AlterEventTriggerStmt),
    /// An `ALTER SYSTEM`.
    AlterSystem(AlterSystemStmt),
    /// A `COMMENT ON`.
    Comment(CommentStmt),
    /// A `DECLARE` cursor.
    Declare(DeclareStmt),
    /// A `FETCH`, `MOVE` or `CLOSE` cursor command.
    Cursor(CursorStmt),
    /// A `DO` anonymous code block.
    Do(DoStmt),
    /// A `CREATE DATABASE`.
    CreateDatabase(CreateDatabaseStmt),
    /// A `CREATE TABLESPACE`.
    CreateTablespace(CreateTablespaceStmt),
    /// An `ALTER TABLESPACE`.
    AlterTablespace(AlterTablespaceStmt),
    /// A `CREATE FOREIGN DATA WRAPPER`.
    CreateForeignDataWrapper(CreateForeignDataWrapperStmt),
    /// A `CALL` of a procedure.
    Call(CallStmt),
    /// A utility statement whose payload is not modelled.
    Utility(UtilityStmt),
    /// An error node produced during recovery, covering the failed statement.
    Error(Span),
    /// An empty statement, produced by a stray `;`.
    Empty(Span),
}

impl Statement {
    /// Returns the source span of the statement.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Select(stmt) => stmt.span,
            Self::Insert(stmt) => stmt.span,
            Self::Update(stmt) => stmt.span,
            Self::Delete(stmt) => stmt.span,
            Self::Merge(stmt) => stmt.span,
            Self::CreateTable(stmt) => stmt.span,
            Self::CreateTableAs(stmt) => stmt.span,
            Self::CreateMaterializedView(stmt) => stmt.span,
            Self::RefreshMaterializedView(stmt) => stmt.span,
            Self::CreateExtension(stmt) => stmt.span,
            Self::AlterExtension(stmt) => stmt.span,
            Self::CreateIndex(stmt) => stmt.span,
            Self::Drop(stmt) => stmt.span,
            Self::AlterTable(stmt) => stmt.span,
            Self::Truncate(stmt) => stmt.span,
            Self::Lock(stmt) => stmt.span,
            Self::Transaction(stmt) => stmt.span,
            Self::Set(stmt) => stmt.span,
            Self::Show(stmt) => stmt.span,
            Self::Explain(stmt) => stmt.span,
            Self::Copy(stmt) => stmt.span,
            Self::Prepare(stmt) => stmt.span,
            Self::PrepareTransaction(stmt) => stmt.span,
            Self::CommitPrepared(stmt) => stmt.span,
            Self::RollbackPrepared(stmt) => stmt.span,
            Self::Execute(stmt) => stmt.span,
            Self::Deallocate(stmt) => stmt.span,
            Self::Discard(stmt) => stmt.span,
            Self::Load(stmt) => stmt.span,
            Self::Listen(stmt) => stmt.span,
            Self::Unlisten(stmt) => stmt.span,
            Self::Notify(stmt) => stmt.span,
            Self::Vacuum(stmt) => stmt.span,
            Self::Analyze(stmt) => stmt.span,
            Self::Cluster(stmt) => stmt.span,
            Self::Reindex(stmt) => stmt.span,
            Self::CreateSequence(stmt) => stmt.span,
            Self::CreateView(stmt) => stmt.span,
            Self::CreateSchema(stmt) => stmt.span,
            Self::CreateRole(stmt) => stmt.span,
            Self::Grant(stmt) => stmt.span,
            Self::AlterDefaultPrivileges(stmt) => stmt.span,
            Self::CreateDomain(stmt) => stmt.span,
            Self::CreateType(stmt) => stmt.span,
            Self::CreateFunction(stmt) => stmt.span,
            Self::CreateTrigger(stmt) => stmt.span,
            Self::AlterSequence(stmt) => stmt.span,
            Self::CreatePublication(stmt) => stmt.span,
            Self::AlterPublication(stmt) => stmt.span,
            Self::CreateSubscription(stmt) => stmt.span,
            Self::AlterSubscription(stmt) => stmt.span,
            Self::CreateAggregate(stmt) => stmt.span,
            Self::CreateTextSearch(stmt) => stmt.span,
            Self::AlterTextSearch(stmt) => stmt.span,
            Self::CreateStatistics(stmt) => stmt.span,
            Self::AlterStatistics(stmt) => stmt.span,
            Self::CreateCast(stmt) => stmt.span,
            Self::CreateOperator(stmt) => stmt.span,
            Self::CreateOperatorClass(stmt) => stmt.span,
            Self::CreateOperatorFamily(stmt) => stmt.span,
            Self::CreatePolicy(stmt) => stmt.span,
            Self::AlterPolicy(stmt) => stmt.span,
            Self::SecurityLabel(stmt) => stmt.span,
            Self::ImportForeignSchema(stmt) => stmt.span,
            Self::CreateForeignTable(stmt) => stmt.span,
            Self::AlterType(stmt) => stmt.span,
            Self::AlterDomain(stmt) => stmt.span,
            Self::AlterRole(stmt) => stmt.span,
            Self::AlterDatabase(stmt) => stmt.span,
            Self::AlterSchema(stmt) => stmt.span,
            Self::CreateServer(stmt) => stmt.span,
            Self::AlterServer(stmt) => stmt.span,
            Self::CreateUserMapping(stmt) => stmt.span,
            Self::AlterUserMapping(stmt) => stmt.span,
            Self::CreateAccessMethod(stmt) => stmt.span,
            Self::CreateCollation(stmt) => stmt.span,
            Self::AlterCollation(stmt) => stmt.span,
            Self::CreateConversion(stmt) => stmt.span,
            Self::CreateLanguage(stmt) => stmt.span,
            Self::CreateTransform(stmt) => stmt.span,
            Self::CreateEventTrigger(stmt) => stmt.span,
            Self::AlterEventTrigger(stmt) => stmt.span,
            Self::AlterSystem(stmt) => stmt.span,
            Self::Comment(stmt) => stmt.span,
            Self::Declare(stmt) => stmt.span,
            Self::Cursor(stmt) => stmt.span,
            Self::Do(stmt) => stmt.span,
            Self::CreateDatabase(stmt) => stmt.span,
            Self::CreateTablespace(stmt) => stmt.span,
            Self::AlterTablespace(stmt) => stmt.span,
            Self::CreateForeignDataWrapper(stmt) => stmt.span,
            Self::Call(stmt) => stmt.span,
            Self::Utility(stmt) => stmt.span,
            Self::Error(span) => *span,
            Self::Empty(span) => *span,
        }
    }
}

// ---------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------

/// A `SELECT` statement: a query body plus trailing `ORDER BY`/`LIMIT`/`OFFSET`.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
    /// The query body, possibly a set operation.
    pub body: SelectBody,
    /// `ORDER BY` items.
    pub order_by: Vec<OrderByItem>,
    /// `LIMIT` expression (`LIMIT ALL` is represented as `None`).
    pub limit: Option<Expr>,
    /// `OFFSET` expression.
    pub offset: Option<Expr>,
    /// `FETCH FIRST ... ROWS ONLY` clause.
    pub fetch: Option<Box<FetchClause>>,
    /// `FOR UPDATE`/`FOR SHARE` row-locking clauses.
    pub locking: Vec<LockingClause>,
    /// Source span of the whole statement.
    pub span: Span,
}

/// The `SELECT ... INTO table` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct IntoClause {
    /// Whether `TEMP`/`TEMPORARY` was written.
    pub temporary: bool,
    /// The destination table.
    pub table: ObjectName,
    /// Source span.
    pub span: Span,
}

/// The body of a query: either a simple select or a set operation.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectBody {
    /// A single `SELECT` with a target list and clauses.
    Simple(Box<SimpleSelect>),
    /// A `UNION`/`INTERSECT`/`EXCEPT` combination.
    SetOp(Box<SetOperation>),
    /// A parenthesized query, preserving its own `ORDER BY`/`LIMIT`.
    Nested(Box<SelectStmt>),
    /// A `VALUES (...), (...)` list.
    Values {
        /// One entry per parenthesized row.
        rows: Vec<Vec<Expr>>,
        /// Source span.
        span: Span,
    },
}

impl SelectBody {
    /// Returns the source span of the body.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Simple(select) => select.span,
            Self::SetOp(op) => op.span,
            Self::Nested(query) => query.span,
            Self::Values { span, .. } => *span,
        }
    }
}

/// The `SELECT ... FROM ... WHERE ...` part of a query.
#[derive(Debug, Clone, PartialEq)]
pub struct SimpleSelect {
    /// `DISTINCT` / `DISTINCT ON (...)`, if present.
    pub distinct: Option<Distinct>,
    /// The target list.
    pub targets: Vec<SelectItem>,
    /// `SELECT ... INTO table`.
    pub into: Option<IntoClause>,
    /// The `FROM` items.
    pub from: Vec<FromItem>,
    /// The `WHERE` predicate.
    pub selection: Option<Expr>,
    /// The `GROUP BY` expressions.
    pub group_by: Vec<GroupByItem>,
    /// The `HAVING` predicate.
    pub having: Option<Expr>,
    /// Named windows from a `WINDOW` clause.
    pub window: Vec<NamedWindow>,
    /// Source span of this part.
    pub span: Span,
}

/// A `DISTINCT` modifier, optionally with an `ON (...)` list.
#[derive(Debug, Clone, PartialEq)]
pub struct Distinct {
    /// The expressions of `DISTINCT ON (...)`, if any.
    pub on: Option<Vec<Expr>>,
    /// Source span.
    pub span: Span,
}

/// A leading `WITH` clause: one or more common table expressions.
#[derive(Debug, Clone, PartialEq)]
pub struct WithClause {
    /// Whether `RECURSIVE` was written.
    pub recursive: bool,
    /// The common table expressions, in source order.
    pub ctes: Vec<CommonTableExpr>,
    /// Source span.
    pub span: Span,
}

/// One `name [(columns)] AS ... (query)` entry of a [`WithClause`].
#[derive(Debug, Clone, PartialEq)]
pub struct CommonTableExpr {
    /// The CTE name.
    pub name: Ident,
    /// Optional column alias list.
    pub columns: Vec<Ident>,
    /// `Some(true)` for `MATERIALIZED`, `Some(false)` for `NOT MATERIALIZED`,
    /// `None` when neither was written.
    pub materialized: Option<bool>,
    /// The CTE body.
    pub query: Box<Statement>,
    /// Source span.
    pub span: Span,
}

/// One `GROUP BY` element.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupByItem {
    /// What kind of grouping element this is.
    pub kind: GroupByItemKind,
    /// Source span.
    pub span: Span,
}

/// The kinds of `GROUP BY` elements.
#[derive(Debug, Clone, PartialEq)]
pub enum GroupByItemKind {
    /// A plain grouping expression.
    Expr(Expr),
    /// `GROUPING SETS (...)`.
    GroupingSets(Vec<GroupByItem>),
    /// `ROLLUP (...)`.
    Rollup(Vec<GroupByItem>),
    /// `CUBE (...)`.
    Cube(Vec<GroupByItem>),
    /// An empty grouping set, written `()`.
    Empty,
}

/// A `FETCH FIRST ... ROWS ONLY` / `WITH TIES` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchClause {
    /// The row count; `None` means the default of one row.
    pub count: Option<Expr>,
    /// Whether `WITH TIES` was written instead of `ONLY`.
    pub with_ties: bool,
    /// Whether `PERCENT` was written.
    pub percent: bool,
    /// Source span.
    pub span: Span,
}

/// A `FOR UPDATE`/`FOR SHARE` row-locking clause.
#[derive(Debug, Clone, PartialEq)]
pub struct LockingClause {
    /// The lock strength.
    pub strength: LockStrength,
    /// Relations named by `OF ...`.
    pub of: Vec<ObjectName>,
    /// How to react to locked rows.
    pub wait: LockWait,
    /// Source span.
    pub span: Span,
}

/// The strength of a row lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStrength {
    /// `FOR UPDATE`
    Update,
    /// `FOR NO KEY UPDATE`
    NoKeyUpdate,
    /// `FOR SHARE`
    Share,
    /// `FOR KEY SHARE`
    KeyShare,
}

/// How a locking clause handles rows locked elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockWait {
    /// Block until the lock is available.
    Default,
    /// `NOWAIT`
    NoWait,
    /// `SKIP LOCKED`
    SkipLocked,
}

/// A `UNION`, `INTERSECT` or `EXCEPT` combination.
#[derive(Debug, Clone, PartialEq)]
pub struct SetOperation {
    /// Which set operator.
    pub op: SetOperator,
    /// Whether `ALL` was written (otherwise duplicates are removed).
    pub all: bool,
    /// Left operand.
    pub left: SelectBody,
    /// Right operand.
    pub right: SelectBody,
    /// Source span.
    pub span: Span,
}

/// The set operator of a [`SetOperation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperator {
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

/// One entry of a select target list.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectItem {
    /// The expression or wildcard.
    pub kind: SelectItemKind,
    /// An output alias.
    pub alias: Option<Ident>,
    /// Source span.
    pub span: Span,
}

/// What a [`SelectItem`] denotes.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItemKind {
    /// A computed expression.
    Expr(Expr),
    /// `*` or `qualifier.*`.
    Wildcard {
        /// The optional qualifier before `.*`.
        qualifier: Option<ObjectName>,
    },
}

/// One `FROM` item, with any joins chained onto it.
#[derive(Debug, Clone, PartialEq)]
pub struct FromItem {
    /// The base relation.
    pub relation: FromRelation,
    /// Joins applied to the base relation, left to right.
    pub joins: Vec<Join>,
    /// Source span.
    pub span: Span,
}

/// A relation appearing in `FROM`.
#[derive(Debug, Clone, PartialEq)]
pub enum FromRelation {
    /// A plain table reference.
    Table {
        /// Table name.
        name: ObjectName,
        /// Optional alias.
        alias: Option<Alias>,
        /// Whether `ONLY` was written, suppressing inheritance children.
        only: bool,
    },
    /// A parenthesized subquery.
    Subquery {
        /// The subquery.
        query: Box<SelectStmt>,
        /// Whether `LATERAL` was written.
        lateral: bool,
        /// Optional alias.
        alias: Option<Alias>,
    },
    /// A set-returning function call such as `generate_series(1, 10) AS g(i)`.
    Function {
        /// The function call expression.
        call: Expr,
        /// Whether `WITH ORDINALITY` was written.
        with_ordinality: bool,
        /// Whether `LATERAL` was written.
        lateral: bool,
        /// Optional alias.
        alias: Option<Alias>,
    },
    /// A relation sampled with `TABLESAMPLE method (percent) [REPEATABLE (seed)]`.
    TableSample {
        /// The sampled relation.
        relation: Box<FromRelation>,
        /// The sampling method.
        method: Ident,
        /// The sampling percentage expression.
        percent: Box<Expr>,
        /// The optional `REPEATABLE` seed.
        repeatable: Option<Box<Expr>>,
        /// Optional alias.
        alias: Option<Alias>,
    },
    /// A `ROWS FROM (function, ...)` clause.
    RowsFrom {
        /// The functions whose rows are combined.
        functions: Vec<Expr>,
        /// Whether `WITH ORDINALITY` was written.
        with_ordinality: bool,
        /// Whether `LATERAL` was written.
        lateral: bool,
        /// Optional alias.
        alias: Option<Alias>,
    },
    /// A parenthesized join tree, optionally aliased.
    Join {
        /// The join tree.
        item: Box<FromItem>,
        /// Optional alias.
        alias: Option<Alias>,
    },
}

impl FromRelation {
    /// Returns the source span of the relation.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Table { name, .. } => name.span,
            Self::Subquery { query, .. } => query.span,
            Self::Function { call, .. } => call.span,
            Self::TableSample { relation, .. } => relation.span(),
            Self::RowsFrom { functions, .. } => functions
                .first()
                .map_or_else(|| Span::empty(0), |expr| expr.span),
            Self::Join { item, .. } => item.span,
        }
    }
}

/// A join applied to a `FROM` item.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// The join kind.
    pub kind: JoinKind,
    /// Whether this is a `NATURAL` join.
    pub natural: bool,
    /// The joined relation.
    pub relation: FromRelation,
    /// The join condition.
    pub constraint: JoinConstraint,
    /// Source span.
    pub span: Span,
}

/// The kind of a [`Join`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// `[INNER] JOIN`
    Inner,
    /// `LEFT [OUTER] JOIN`
    Left,
    /// `RIGHT [OUTER] JOIN`
    Right,
    /// `FULL [OUTER] JOIN`
    Full,
    /// `CROSS JOIN`
    Cross,
}

/// The condition of a [`Join`].
#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    /// No condition (for example `CROSS JOIN`).
    None,
    /// `ON expression`.
    On(Expr),
    /// `USING (column, ...)`.
    Using(Vec<Ident>),
}

/// One `ORDER BY` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    /// The sort expression.
    pub expr: Expr,
    /// Explicit `ASC`/`DESC`, if written.
    pub order: Option<SortOrder>,
    /// Explicit `NULLS FIRST`/`NULLS LAST`, if written.
    pub nulls: Option<NullsOrder>,
    /// Optional `USING operator` sort operator, kept as source text.
    pub using: Option<String>,
    /// Source span.
    pub span: Span,
}

/// Sort direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    /// `ASC`
    Asc,
    /// `DESC`
    Desc,
}

/// Placement of nulls in a sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    /// `NULLS FIRST`
    First,
    /// `NULLS LAST`
    Last,
}

// ---------------------------------------------------------------------------
// INSERT / UPDATE / DELETE
// ---------------------------------------------------------------------------

/// An `INSERT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
    /// Target table.
    pub table: ObjectName,
    /// Optional target table alias from `AS alias`.
    pub alias: Option<Ident>,
    /// Optional target column list.
    pub columns: Vec<Ident>,
    /// `OVERRIDING SYSTEM/USER VALUE`, if written.
    pub overriding: Option<Overriding>,
    /// The row source.
    pub source: InsertSource,
    /// Optional `ON CONFLICT` clause.
    pub on_conflict: Option<OnConflict>,
    /// `RETURNING` items.
    pub returning: Vec<SelectItem>,
    /// Source span.
    pub span: Span,
}

/// Where an `INSERT` gets its rows.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (row), ...`.
    Values(Vec<Vec<Expr>>),
    /// A `SELECT` (or `VALUES`-less query).
    Select(Box<SelectStmt>),
    /// `DEFAULT VALUES`.
    DefaultValues,
}

/// An `OVERRIDING` clause of `INSERT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overriding {
    /// `OVERRIDING SYSTEM VALUE`
    System,
    /// `OVERRIDING USER VALUE`
    User,
}

/// An `ON CONFLICT` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    /// Optional conflict target.
    pub target: Option<ConflictTarget>,
    /// Optional index predicate following the target: `ON CONFLICT (...) WHERE ...`.
    pub target_where: Option<Expr>,
    /// What to do on conflict.
    pub action: ConflictAction,
    /// Source span.
    pub span: Span,
}

/// The target of an `ON CONFLICT` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum ConflictTarget {
    /// `ON CONFLICT (column, ...)`.
    Columns(Vec<Ident>),
    /// `ON CONFLICT (expr [COLLATE c] [opclass], ...)` with expressions or an
    /// operator class.
    Expressions(Vec<ConflictTargetItem>),
    /// `ON CONFLICT ON CONSTRAINT name`.
    Constraint(Ident),
}

/// One item of an expression-based conflict target.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictTargetItem {
    /// The indexed expression, including any `COLLATE` clause.
    pub expr: Expr,
    /// Optional operator class name.
    pub opclass: Option<ObjectName>,
}

/// The action of an `ON CONFLICT` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum ConflictAction {
    /// `DO NOTHING`.
    DoNothing,
    /// `DO UPDATE SET ... [WHERE ...]`.
    DoUpdate {
        /// The `SET` assignments.
        assignments: Vec<Assignment>,
        /// Optional `WHERE` predicate.
        where_clause: Option<Expr>,
    },
}

/// A `SET column = value` assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// The assigned column, possibly qualified.
    pub target: Vec<Ident>,
    /// Array subscripts applied to the target column, outermost last.
    pub subscripts: Vec<AssignmentSubscript>,
    /// The new value.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// One array subscript in an assignment target such as `a[1:2]`.
#[derive(Debug, Clone, PartialEq)]
pub struct AssignmentSubscript {
    /// Lower bound or index.
    pub lower: Option<Box<Expr>>,
    /// Upper bound of a slice.
    pub upper: Option<Box<Expr>>,
    /// Whether this is a slice (`:` was written).
    pub is_slice: bool,
}

/// An `UPDATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
    /// Whether `ONLY` was written.
    pub only: bool,
    /// Target table.
    pub table: ObjectName,
    /// Optional alias.
    pub alias: Option<Ident>,
    /// The `SET` assignments.
    pub assignments: Vec<Assignment>,
    /// Optional `FROM` items.
    pub from: Vec<FromItem>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// `RETURNING` items.
    pub returning: Vec<SelectItem>,
    /// Source span.
    pub span: Span,
}

/// A `DELETE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
    /// Whether `ONLY` was written.
    pub only: bool,
    /// Target table.
    pub table: ObjectName,
    /// Optional alias.
    pub alias: Option<Ident>,
    /// Optional `USING` items.
    pub using: Vec<FromItem>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// `RETURNING` items.
    pub returning: Vec<SelectItem>,
    /// Source span.
    pub span: Span,
}

/// A `MERGE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
    /// The target table.
    pub target: ObjectName,
    /// Optional target alias.
    pub target_alias: Option<Ident>,
    /// The source relation.
    pub source: FromRelation,
    /// The `ON` join condition.
    pub on: Expr,
    /// The `WHEN` clauses, in source order.
    pub whens: Vec<MergeWhen>,
    /// `RETURNING` items.
    pub returning: Vec<SelectItem>,
    /// Source span.
    pub span: Span,
}

/// One `WHEN ... THEN ...` clause of a [`MergeStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct MergeWhen {
    /// `true` for `WHEN MATCHED`, `false` for `WHEN NOT MATCHED`.
    pub matched: bool,
    /// Optional `AND` condition.
    pub condition: Option<Expr>,
    /// The action to take.
    pub action: MergeAction,
    /// Source span.
    pub span: Span,
}

/// The action of a [`MergeWhen`] clause.
#[derive(Debug, Clone, PartialEq)]
pub enum MergeAction {
    /// `UPDATE SET ...`
    Update {
        /// The assignments.
        assignments: Vec<Assignment>,
    },
    /// `DELETE`
    Delete,
    /// `DO NOTHING`
    DoNothing,
    /// `INSERT [(columns)] [OVERRIDING ...] VALUES (...)`
    Insert {
        /// Optional column list.
        columns: Vec<Ident>,
        /// Optional `OVERRIDING` clause.
        overriding: Option<Overriding>,
        /// The inserted values.
        values: Vec<Expr>,
    },
}

// ---------------------------------------------------------------------------
// CREATE / DROP / ALTER / TRUNCATE
// ---------------------------------------------------------------------------

/// A `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    /// Table name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the table is `TEMP`/`TEMPORARY`.
    pub temporary: bool,
    /// Column definitions.
    pub columns: Vec<ColumnDef>,
    /// Table-level constraints.
    pub constraints: Vec<TableConstraint>,
    /// Access method from `USING method`.
    pub using: Option<Ident>,
    /// `WITH (name = value, ...)` storage parameters.
    pub storage_parameters: Vec<StorageParameter>,
    /// `TABLESPACE name`.
    pub tablespace: Option<ObjectName>,
    /// `PARTITION BY ...`.
    pub partition_by: Option<PartitionBy>,
    /// `OF type` for a typed table.
    pub of_type: Option<TypeName>,
    /// `PARTITION OF parent ...` for a partition.
    pub partition_of: Option<PartitionOf>,
    /// `INHERITS (parent, ...)`.
    pub inherits: Vec<ObjectName>,
    /// `LIKE source [INCLUDING ...]` clauses.
    pub like: Vec<TableLikeClause>,
    /// `ON COMMIT` action.
    pub on_commit: Option<String>,
    /// Source span.
    pub span: Span,
}

/// One `LIKE source [INCLUDING ...]` clause of `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct TableLikeClause {
    /// The table copied from.
    pub source: ObjectName,
    /// `INCLUDING`/`EXCLUDING` option names, upper-cased.
    pub options: Vec<String>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE TABLE ... AS SELECT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableAsStmt {
    /// New table name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the table is temporary.
    pub temporary: bool,
    /// Optional column aliases.
    pub columns: Vec<Ident>,
    /// Optional `USING` access method.
    pub using: Option<Ident>,
    /// `WITH (...)` storage parameters.
    pub storage_parameters: Vec<StorageParameter>,
    /// Optional `TABLESPACE`.
    pub tablespace: Option<ObjectName>,
    /// The query that fills the table.
    pub query: Box<SelectStmt>,
    /// `AS EXECUTE name (args)` source, when used instead of a query.
    pub execute: Option<ExecuteStmt>,
    /// `ON COMMIT` action, if written.
    pub on_commit: Option<String>,
    /// `Some(true)` for `WITH DATA`, `Some(false)` for `WITH NO DATA`.
    pub with_data: Option<bool>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE MATERIALIZED VIEW` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateMaterializedViewStmt {
    /// View name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional column aliases.
    pub columns: Vec<Ident>,
    /// Optional `USING` access method.
    pub using: Option<Ident>,
    /// `WITH (...)` storage parameters.
    pub storage_parameters: Vec<StorageParameter>,
    /// Optional `TABLESPACE`.
    pub tablespace: Option<ObjectName>,
    /// The view query.
    pub query: Box<SelectStmt>,
    /// `Some(true)` for `WITH DATA`, `Some(false)` for `WITH NO DATA`.
    pub with_data: Option<bool>,
    /// Source span.
    pub span: Span,
}

/// A `REFRESH MATERIALIZED VIEW` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshMaterializedViewStmt {
    /// View name.
    pub name: ObjectName,
    /// Whether `CONCURRENTLY` was written.
    pub concurrently: bool,
    /// `Some(true)` for `WITH DATA`, `Some(false)` for `WITH NO DATA`.
    pub with_data: Option<bool>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE EXTENSION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateExtensionStmt {
    /// Extension name.
    pub name: Ident,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional target schema.
    pub schema: Option<Ident>,
    /// Optional version.
    pub version: Option<String>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// Source span.
    pub span: Span,
}

/// An `ALTER EXTENSION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterExtensionStmt {
    /// Extension name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterExtensionAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterExtensionStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterExtensionAction {
    /// `UPDATE [TO version]`
    Update(Option<String>),
    /// `SET SCHEMA name`
    SetSchema(Ident),
}

/// One `name = value` storage parameter of `CREATE TABLE ... WITH (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageParameter {
    /// Parameter name.
    pub name: Ident,
    /// Parameter value.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// A `PARTITION BY` clause of `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionBy {
    /// The partitioning strategy.
    pub strategy: PartitionStrategy,
    /// The partition key expressions.
    pub columns: Vec<Expr>,
    /// Source span.
    pub span: Span,
}

/// The strategy of a [`PartitionBy`] clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionStrategy {
    /// `RANGE`
    Range,
    /// `LIST`
    List,
    /// `HASH`
    Hash,
}

/// A column definition inside `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: Ident,
    /// Raw column type.
    pub type_name: TypeName,
    /// Inline constraints.
    pub constraints: Vec<ColumnConstraint>,
    /// Source span.
    pub span: Span,
}

/// An inline column constraint, optionally named.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnConstraint {
    /// `CONSTRAINT name`, if written.
    pub name: Option<Ident>,
    /// The constraint itself.
    pub kind: ColumnConstraintKind,
    /// Source span.
    pub span: Span,
}

/// The kinds of inline column constraints.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraintKind {
    /// `NOT NULL`
    NotNull,
    /// `NULL`
    Null,
    /// `PRIMARY KEY`
    PrimaryKey,
    /// `UNIQUE`
    Unique,
    /// `DEFAULT expression`
    Default(Expr),
    /// `CHECK (expression)`
    Check(Expr),
    /// `REFERENCES table [(columns)] [ON DELETE/UPDATE ...]`
    References(Reference),
    /// `COLLATE name`
    Collate(ObjectName),
    /// `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY`
    Identity {
        /// Whether `ALWAYS` was written (otherwise `BY DEFAULT`).
        always: bool,
    },
    /// `GENERATED ALWAYS AS (expression) STORED|VIRTUAL`
    Generated {
        /// The generation expression.
        expr: Expr,
        /// Whether the value is `STORED` (otherwise `VIRTUAL`).
        stored: bool,
    },
}

/// A foreign-key reference.
#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    /// Referenced table.
    pub table: ObjectName,
    /// Referenced columns, if listed.
    pub columns: Vec<Ident>,
    /// `ON DELETE` action.
    pub on_delete: Option<ReferenceAction>,
    /// `ON UPDATE` action.
    pub on_update: Option<ReferenceAction>,
}

/// A referential action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceAction {
    /// `CASCADE`
    Cascade,
    /// `RESTRICT`
    Restrict,
    /// `NO ACTION`
    NoAction,
    /// `SET NULL`
    SetNull,
    /// `SET DEFAULT`
    SetDefault,
}

/// A table-level constraint inside `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    /// `CONSTRAINT name`, if written.
    pub name: Option<Ident>,
    /// The constraint itself.
    pub kind: TableConstraintKind,
    /// Source span.
    pub span: Span,
}

/// The kinds of table-level constraints.
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraintKind {
    /// `PRIMARY KEY (columns)`
    PrimaryKey(Vec<Ident>),
    /// `PRIMARY KEY USING INDEX index`
    PrimaryKeyUsingIndex(ObjectName),
    /// `UNIQUE (columns)`
    Unique(Vec<Ident>),
    /// `UNIQUE USING INDEX index`
    UniqueUsingIndex(ObjectName),
    /// `CHECK (expression)`
    Check(Expr),
    /// `NOT NULL column`
    NotNull(Ident),
    /// `FOREIGN KEY (columns) REFERENCES ...`
    ForeignKey {
        /// Local columns.
        columns: Vec<Ident>,
        /// The referenced table and columns.
        references: Reference,
    },
    /// `EXCLUDE USING method (...)`, kept as source text.
    Exclude(String),
}

/// A `CREATE INDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    /// Whether the index is `UNIQUE`.
    pub unique: bool,
    /// Whether `CONCURRENTLY` was written.
    pub concurrently: bool,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional index name.
    pub name: Option<ObjectName>,
    /// Whether `ONLY` was written before the table.
    pub only: bool,
    /// The indexed table.
    pub table: ObjectName,
    /// Optional access method from `USING`.
    pub method: Option<Ident>,
    /// The indexed expressions.
    pub columns: Vec<IndexColumn>,
    /// `INCLUDE (...)` columns.
    pub include: Vec<Ident>,
    /// `WITH (...)` storage parameters.
    pub storage_parameters: Vec<StorageParameter>,
    /// Optional `TABLESPACE`.
    pub tablespace: Option<ObjectName>,
    /// Whether `NULLS NOT DISTINCT` was written.
    pub nulls_not_distinct: bool,
    /// Optional partial-index predicate.
    pub where_clause: Option<Expr>,
    /// Source span.
    pub span: Span,
}

/// One expression in a `CREATE INDEX` column list.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexColumn {
    /// The indexed expression.
    pub expr: Expr,
    /// Optional `COLLATE`.
    pub collate: Option<ObjectName>,
    /// Optional operator class.
    pub opclass: Option<ObjectName>,
    /// Parenthesized operator-class options.
    pub opclass_options: Vec<StorageParameter>,
    /// Optional sort direction.
    pub order: Option<SortOrder>,
    /// Optional null ordering.
    pub nulls: Option<NullsOrder>,
    /// Source span.
    pub span: Span,
}

/// A `DROP` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropStmt {
    /// What kind of object is dropped.
    pub object_type: DropObjectType,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// The objects to drop.
    pub names: Vec<ObjectName>,
    /// Whether `CASCADE` was written (otherwise `RESTRICT`/default).
    pub cascade: bool,
    /// User of a `DROP USER MAPPING`.
    pub user: Option<Ident>,
    /// Server of a `DROP USER MAPPING`.
    pub server: Option<Ident>,
    /// Type of a `DROP TRANSFORM`.
    pub transform_type: Option<TypeName>,
    /// Language of a `DROP TRANSFORM`.
    pub transform_language: Option<Ident>,
    /// Relation named after `ON` for `DROP TRIGGER`, `DROP RULE` and
    /// `DROP POLICY`.
    pub relation: Option<ObjectName>,
    /// Table of a `DROP TRIGGER name ON table`.
    pub on_object: Option<ObjectName>,
    /// Whether `DROP INDEX CONCURRENTLY` was written.
    pub concurrently: bool,
    /// Access method of `DROP OPERATOR CLASS/FAMILY ... USING method`.
    pub using: Option<Ident>,
    /// Function signatures written after each name, aligned with `names`.
    pub signatures: Vec<Vec<TypeName>>,
    /// Source span.
    pub span: Span,
}

/// Object kinds accepted by `DROP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropObjectType {
    /// `TABLE`
    Table,
    /// `INDEX`
    Index,
    /// `VIEW`
    View,
    /// `MATERIALIZED VIEW`
    MaterializedView,
    /// `SEQUENCE`
    Sequence,
    /// `SCHEMA`
    Schema,
    /// `DATABASE`
    Database,
    /// `TYPE`
    Type,
    /// `FUNCTION`
    Function,
    /// `PUBLICATION`
    Publication,
    /// `SUBSCRIPTION`
    Subscription,
    /// `AGGREGATE`
    Aggregate,
    /// `STATISTICS`
    Statistics,
    /// `POLICY`
    Policy,
    /// `ROLE`
    Role,
    /// `DOMAIN`
    Domain,
    /// `CAST`
    Cast,
    /// `OPERATOR`
    Operator,
    /// `OPERATOR CLASS`
    OperatorClass,
    /// `OPERATOR FAMILY`
    OperatorFamily,
    /// `EXTENSION`
    Extension,
    /// `SERVER`
    Server,
    /// `USER MAPPING`
    UserMapping,
    /// `FOREIGN TABLE`
    ForeignTable,
    /// `ACCESS METHOD`
    AccessMethod,
    /// `TABLESPACE`
    Tablespace,
    /// `TRIGGER`
    Trigger,
    /// `COLLATION`
    Collation,
    /// `CONVERSION`
    Conversion,
    /// `LANGUAGE`
    Language,
    /// `TRANSFORM`
    Transform,
    /// `EVENT TRIGGER`
    EventTrigger,
    /// `RULE`
    Rule,
    /// `TEXT SEARCH PARSER`
    TextSearchParser,
    /// `TEXT SEARCH DICTIONARY`
    TextSearchDictionary,
    /// `TEXT SEARCH TEMPLATE`
    TextSearchTemplate,
    /// `TEXT SEARCH CONFIGURATION`
    TextSearchConfiguration,
    /// `FOREIGN DATA WRAPPER`
    ForeignDataWrapper,
    /// `PROCEDURE`
    Procedure,
}

/// An `ALTER TABLE` statement (a stub covering common actions).
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTableStmt {
    /// The altered object kind (`TABLE`, `INDEX`, `VIEW`, ...).
    pub object_kind: String,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Whether `ONLY` was written.
    pub only: bool,
    /// The table name.
    pub table: ObjectName,
    /// The requested actions.
    pub actions: Vec<AlterTableAction>,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterTableStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    /// `ADD [COLUMN] ...`
    AddColumn {
        /// Whether `IF NOT EXISTS` was written.
        if_not_exists: bool,
        /// The new column definition.
        column: ColumnDef,
    },
    /// `DROP [COLUMN] ...`
    DropColumn {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// The column name.
        name: Ident,
    },
    /// `RENAME TO name`
    RenameTable(Ident),
    /// `RENAME [COLUMN] old TO new`
    RenameColumn {
        /// Old name.
        old: Ident,
        /// New name.
        new: Ident,
    },
    /// `ALTER [COLUMN] name SET DEFAULT expression`
    SetDefault {
        /// Column name.
        column: Ident,
        /// New default.
        value: Expr,
    },
    /// `ALTER [COLUMN] name DROP DEFAULT`
    DropDefault {
        /// Column name.
        column: Ident,
    },
    /// `ALTER [COLUMN] name SET NOT NULL`
    SetNotNull {
        /// Column name.
        column: Ident,
    },
    /// `ALTER [COLUMN] name DROP NOT NULL`
    DropNotNull {
        /// Column name.
        column: Ident,
    },
    /// `ALTER [COLUMN] name TYPE type [USING expression]`
    AlterColumnType {
        /// Column name.
        column: Ident,
        /// New type.
        type_name: TypeName,
        /// Optional conversion expression.
        using: Option<Expr>,
    },
    /// `ADD table_constraint`
    AddConstraint(TableConstraint),
    /// `VALIDATE CONSTRAINT [IF EXISTS] name`
    ValidateConstraint {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// Constraint name.
        name: Ident,
    },
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `ATTACH PARTITION child FOR VALUES ...`
    AttachPartition {
        /// The partition being attached.
        partition: ObjectName,
        /// Its bound.
        bound: PartitionBound,
    },
    /// `DETACH PARTITION child [CONCURRENTLY] [FINALIZE]`
    DetachPartition {
        /// The partition being detached.
        partition: ObjectName,
        /// Whether `CONCURRENTLY` was written.
        concurrently: bool,
        /// Whether `FINALIZE` was written.
        finalize: bool,
    },
    /// `DROP CONSTRAINT name [CASCADE]`
    DropConstraint {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// Constraint name.
        name: Ident,
        /// Whether `CASCADE` was written.
        cascade: bool,
    },
    /// `SET (name = value, ...)`
    SetStorageParameters(Vec<StorageParameter>),
    /// `CLUSTER ON index`
    ClusterOn(Ident),
    /// `SET WITHOUT CLUSTER`
    SetWithoutCluster,
    /// `REPLICA IDENTITY kind [USING INDEX index]`
    ReplicaIdentity {
        /// `DEFAULT`, `NOTHING`, `FULL` or `USING INDEX`.
        kind: String,
        /// Index name for `USING INDEX`.
        index: Option<ObjectName>,
    },
    /// `INHERIT parent`
    Inherit(ObjectName),
    /// `NO INHERIT parent`
    NoInherit(ObjectName),
    /// `ALTER [COLUMN] name SET STATISTICS value`
    SetStatistics {
        /// Column name.
        column: Ident,
        /// New statistics target.
        value: Expr,
    },
    /// `ALTER [COLUMN] name SET STORAGE value`
    SetStorage {
        /// Column name.
        column: Ident,
        /// Storage mode.
        value: String,
    },
    /// `ALTER [COLUMN] name SET COMPRESSION value`
    SetCompression {
        /// Column name.
        column: Ident,
        /// Compression method.
        value: String,
    },
    /// `ALTER [COLUMN] name ADD GENERATED ... AS IDENTITY`
    AddIdentity {
        /// Column name.
        column: Ident,
        /// Whether `ALWAYS` was written.
        always: bool,
    },
    /// `ALTER CONSTRAINT name [ENFORCED|DEFERRABLE|...]`
    AlterConstraint {
        /// Constraint name.
        name: Ident,
        /// The attribute words as written.
        attributes: String,
    },
    /// `RENAME CONSTRAINT old TO new`
    RenameConstraint {
        /// Old name.
        old: Ident,
        /// New name.
        new: Ident,
    },
    /// `SET LOGGED` / `SET UNLOGGED`
    SetLogged(bool),
    /// `SET SCHEMA name`
    SetSchema(Ident),
    /// `SET TABLESPACE name`
    SetTablespace(ObjectName),
    /// `SET ACCESS METHOD name` or `SET ACCESS METHOD DEFAULT`
    SetAccessMethod(Option<Ident>),
    /// `RESET (name = value, ...)`
    ResetStorageParameters(Vec<StorageParameter>),
    /// `ALTER [COLUMN] name DROP IDENTITY [IF EXISTS]`
    DropIdentity {
        /// Column name.
        column: Ident,
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
    },
    /// `ALTER COLUMN name RESET (name, ...)`
    ResetColumnStorageParameters {
        /// Column name.
        column: Ident,
        /// Options to reset.
        parameters: Vec<StorageParameter>,
    },
    /// `ALTER COLUMN name SET GENERATED ALWAYS|BY DEFAULT`
    SetGenerated {
        /// Column name.
        column: Ident,
        /// Whether `ALWAYS` was written instead of `BY DEFAULT`.
        always: bool,
    },
    /// `ALTER COLUMN name SET EXPRESSION AS (expr)`
    SetExpression {
        /// Column name.
        column: Ident,
        /// Generation expression.
        expr: Expr,
    },
    /// `ALTER COLUMN name DROP EXPRESSION [IF EXISTS]`
    DropExpression {
        /// Column name.
        column: Ident,
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
    },
    /// `ENABLE`/`DISABLE`/`FORCE`/`NO FORCE ROW LEVEL SECURITY`
    RowSecurity(RowSecurityAction),
    /// `ENABLE`/`DISABLE TRIGGER name|ALL|USER`, optionally with
    /// `REPLICA` or `ALWAYS`.
    EnableTrigger {
        /// The trigger(s) affected.
        target: TriggerTarget,
        /// How the affected triggers fire under `session_replication_role`.
        mode: TriggerFireMode,
    },
}

/// A `TRUNCATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncateStmt {
    /// The tables to truncate.
    pub tables: Vec<ObjectName>,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Whether `ONLY` was written, suppressing inheritance children.
    pub only: bool,
    /// `Some(true)` for `RESTART IDENTITY`, `Some(false)` for
    /// `CONTINUE IDENTITY`, `None` when not written.
    pub restart_identity: Option<bool>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// Source span.
    pub span: Span,
}

/// A `LOCK TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct LockStmt {
    /// The tables to lock.
    pub tables: Vec<ObjectName>,
    /// Requested lock mode, if specified.
    pub mode: Option<LockTableMode>,
    /// Whether `NOWAIT` was written.
    pub nowait: bool,
    /// Source span.
    pub span: Span,
}

/// Lock modes accepted by `LOCK TABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockTableMode {
    /// `ACCESS SHARE`.
    AccessShare,
    /// `ROW SHARE`.
    RowShare,
    /// `ROW EXCLUSIVE`.
    RowExclusive,
    /// `SHARE UPDATE EXCLUSIVE`.
    ShareUpdateExclusive,
    /// `SHARE`.
    Share,
    /// `SHARE ROW EXCLUSIVE`.
    ShareRowExclusive,
    /// `EXCLUSIVE`.
    Exclusive,
    /// `ACCESS EXCLUSIVE`.
    AccessExclusive,
}

impl LockTableMode {
    /// Returns the canonical SQL spelling of the lock mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AccessShare => "ACCESS SHARE",
            Self::RowShare => "ROW SHARE",
            Self::RowExclusive => "ROW EXCLUSIVE",
            Self::ShareUpdateExclusive => "SHARE UPDATE EXCLUSIVE",
            Self::Share => "SHARE",
            Self::ShareRowExclusive => "SHARE ROW EXCLUSIVE",
            Self::Exclusive => "EXCLUSIVE",
            Self::AccessExclusive => "ACCESS EXCLUSIVE",
        }
    }
}

/// A `CREATE SEQUENCE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSequenceStmt {
    /// Sequence name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the sequence is temporary.
    pub temporary: bool,
    /// Sequence options in source order.
    pub options: Vec<SequenceOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER SEQUENCE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterSequenceStmt {
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Sequence name.
    pub name: ObjectName,
    /// Sequence options in source order.
    pub options: Vec<SequenceOption>,
    /// Source span.
    pub span: Span,
}

/// One option of a sequence statement.
#[derive(Debug, Clone, PartialEq)]
pub struct SequenceOption {
    /// The option.
    pub kind: SequenceOptionKind,
    /// Source span.
    pub span: Span,
}

/// The kinds of sequence options.
#[derive(Debug, Clone, PartialEq)]
pub enum SequenceOptionKind {
    /// `AS type`
    DataType(TypeName),
    /// `INCREMENT [BY] n`
    Increment(Expr),
    /// `MINVALUE n` or `NO MINVALUE`
    MinValue(Option<Expr>),
    /// `MAXVALUE n` or `NO MAXVALUE`
    MaxValue(Option<Expr>),
    /// `START [WITH] n`
    Start(Expr),
    /// `CACHE n`
    Cache(Expr),
    /// `CYCLE` or `NO CYCLE`
    Cycle(bool),
    /// `OWNED BY table.column` or `OWNED BY NONE`
    OwnedBy(Option<ObjectName>),
    /// `RESTART [[WITH] n]`
    Restart(Option<Expr>),
}

/// A `CREATE VIEW` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewStmt {
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// Whether the view is temporary.
    pub temporary: bool,
    /// View name.
    pub name: ObjectName,
    /// Optional column aliases.
    pub columns: Vec<Ident>,
    /// The view query.
    pub query: Box<SelectStmt>,
    /// Optional check option.
    pub check_option: Option<CheckOption>,
    /// Source span.
    pub span: Span,
}

/// The `CHECK OPTION` of a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOption {
    /// `LOCAL CHECK OPTION`
    Local,
    /// `CASCADED CHECK OPTION`
    Cascaded,
}

/// A `CREATE SCHEMA` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSchemaStmt {
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// The schema name, if written.
    pub name: Option<Ident>,
    /// The `AUTHORIZATION` role, if written.
    pub authorization: Option<Ident>,
    /// Schema elements created inside the schema (CREATE ... / GRANT ...).
    pub elements: Vec<Statement>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE ROLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateRoleStmt {
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Role name.
    pub name: Ident,
    /// Role options in source order.
    pub options: Vec<RoleOption>,
    /// Source span.
    pub span: Span,
}

/// One option of a [`CreateRoleStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct RoleOption {
    /// Option name, upper-cased (for example `LOGIN` or `CONNECTION LIMIT`).
    pub name: String,
    /// Optional raw value.
    pub value: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE DOMAIN` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateDomainStmt {
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Domain name.
    pub name: ObjectName,
    /// Underlying type.
    pub type_name: TypeName,
    /// Optional `COLLATE`.
    pub collate: Option<ObjectName>,
    /// Optional `DEFAULT` expression.
    pub default: Option<Expr>,
    /// Domain constraints.
    pub constraints: Vec<ColumnConstraint>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE TYPE ... AS ENUM` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTypeStmt {
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Type name.
    pub name: ObjectName,
    /// The enum labels.
    pub labels: Vec<String>,
    /// Composite attributes from `AS (...)`.
    pub attributes: Vec<ColumnDef>,
    /// Raw type options from `AS RANGE (...)` or the base-type form.
    pub options: Vec<StorageParameter>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE FUNCTION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateFunctionStmt {
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// Whether this was `CREATE PROCEDURE`.
    pub is_procedure: bool,
    /// Function name.
    pub name: ObjectName,
    /// The parameters.
    pub args: Vec<FunctionParameter>,
    /// Optional `RETURNS type`.
    pub returns: Option<TypeName>,
    /// Whether `RETURNS SETOF` was written.
    pub returns_set: bool,
    /// Columns from `RETURNS TABLE (...)`, empty otherwise.
    pub returns_table: Vec<ColumnDef>,
    /// Optional `LANGUAGE name`.
    pub language: Option<Ident>,
    /// The function body, from `AS '...'` or `AS $$...$$`.
    pub body: Option<String>,
    /// Additional options in source order.
    pub options: Vec<FunctionOption>,
    /// Source span.
    pub span: Span,
}

/// One parameter of a [`CreateFunctionStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionParameter {
    /// Parameter mode.
    pub mode: FunctionParamMode,
    /// Optional parameter name.
    pub name: Option<Ident>,
    /// Parameter type.
    pub type_name: TypeName,
    /// Optional default expression.
    pub default: Option<Expr>,
    /// Source span.
    pub span: Span,
}

/// The mode of a function parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionParamMode {
    /// `IN` (default)
    In,
    /// `OUT`
    Out,
    /// `INOUT`
    InOut,
    /// `VARIADIC`
    Variadic,
}

/// One raw option of a [`CreateFunctionStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionOption {
    /// Option name, upper-cased.
    pub name: String,
    /// Optional raw value.
    pub value: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE TRIGGER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTriggerStmt {
    /// Trigger name.
    pub name: Ident,
    /// When the trigger fires.
    pub timing: TriggerTiming,
    /// The triggering events.
    pub events: Vec<TriggerEvent>,
    /// The table the trigger is attached to.
    pub table: ObjectName,
    /// Whether `FOR EACH ROW` was written (otherwise statement-level).
    pub for_each_row: bool,
    /// Optional `WHEN (...)` condition.
    pub when: Option<Expr>,
    /// The trigger function.
    pub function: ObjectName,
    /// String arguments passed to the function.
    pub args: Vec<String>,
    /// Source span.
    pub span: Span,
}

/// When a trigger fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    /// `BEFORE`
    Before,
    /// `AFTER`
    After,
    /// `INSTEAD OF`
    InsteadOf,
}

/// One event of a [`CreateTriggerStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerEvent {
    /// The event kind.
    pub kind: TriggerEventKind,
    /// Source span.
    pub span: Span,
}

/// The kind of a [`TriggerEvent`].
#[derive(Debug, Clone, PartialEq)]
pub enum TriggerEventKind {
    /// `INSERT`
    Insert,
    /// `UPDATE [OF columns]`
    Update(Vec<Ident>),
    /// `DELETE`
    Delete,
    /// `TRUNCATE`
    Truncate,
}

/// A generic `name [= value]` option used by several utility statements.
///
/// The value is the exact source text of the tokens after `=`, so it can carry
/// operators, type names and lists without being interpreted.
#[derive(Debug, Clone, PartialEq)]
pub struct RawOption {
    /// Option name, upper-cased.
    pub name: String,
    /// Raw option value, if `=` was written.
    pub value: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE PUBLICATION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreatePublicationStmt {
    /// Publication name.
    pub name: Ident,
    /// Optional table/schema target.
    pub target: Option<PublicationTarget>,
    /// `WITH (...)` options.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// What a publication publishes.
#[derive(Debug, Clone, PartialEq)]
pub enum PublicationTarget {
    /// `FOR ALL TABLES`
    AllTables,
    /// `FOR TABLE ...`
    Tables(Vec<ObjectName>),
    /// `FOR TABLES IN SCHEMA ...`
    TablesInSchema(Vec<ObjectName>),
}

/// An `ALTER PUBLICATION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterPublicationStmt {
    /// Publication name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterPublicationAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterPublicationStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterPublicationAction {
    /// `ADD TABLE ...`
    AddTables(Vec<ObjectName>),
    /// `SET TABLE ...`
    SetTables(Vec<ObjectName>),
    /// `DROP TABLE ...`
    DropTables(Vec<ObjectName>),
    /// `ADD TABLES IN SCHEMA ...`
    AddTablesInSchema(Vec<ObjectName>),
    /// `SET TABLES IN SCHEMA ...`
    SetTablesInSchema(Vec<ObjectName>),
    /// `DROP TABLES IN SCHEMA ...`
    DropTablesInSchema(Vec<ObjectName>),
    /// `SET (options)`
    SetOptions(Vec<RawOption>),
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
}

/// A `CREATE SUBSCRIPTION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSubscriptionStmt {
    /// Subscription name.
    pub name: Ident,
    /// The connection string.
    pub connection: String,
    /// The subscribed publications.
    pub publications: Vec<Ident>,
    /// `WITH (...)` options.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER SUBSCRIPTION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterSubscriptionStmt {
    /// Subscription name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterSubscriptionAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterSubscriptionStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterSubscriptionAction {
    /// `CONNECTION 'conninfo'`
    Connection(String),
    /// `SET PUBLICATION ...`
    SetPublication(Vec<Ident>),
    /// `ADD PUBLICATION ...`
    AddPublication(Vec<Ident>),
    /// `DROP PUBLICATION ...`
    DropPublication(Vec<Ident>),
    /// `REFRESH PUBLICATION`
    RefreshPublication,
    /// `ENABLE`
    Enable,
    /// `DISABLE`
    Disable,
    /// `SET (options)`
    SetOptions(Vec<RawOption>),
    /// `RENAME TO name`
    RenameTo(Ident),
}

/// A `CREATE AGGREGATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateAggregateStmt {
    /// Aggregate name.
    pub name: ObjectName,
    /// Argument types (empty in the legacy option form).
    pub args: Vec<TypeName>,
    /// Whether `ORDER BY` appeared in the argument list (ordered-set aggregate).
    pub ordered_set: bool,
    /// Aggregate options.
    pub options: Vec<RawOption>,
    /// Whether the legacy form `(BASETYPE = ..., SFUNC = ...)` was used.
    pub legacy: bool,
    /// Source span.
    pub span: Span,
}

/// The kind of a text search object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSearchKind {
    /// `CONFIGURATION`
    Configuration,
    /// `DICTIONARY`
    Dictionary,
    /// `PARSER`
    Parser,
    /// `TEMPLATE`
    Template,
}

/// A `CREATE TEXT SEARCH ...` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTextSearchStmt {
    /// Which text search object.
    pub kind: TextSearchKind,
    /// Object name.
    pub name: ObjectName,
    /// Parenthesized options.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER TEXT SEARCH ...` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTextSearchStmt {
    /// Which text search object.
    pub kind: TextSearchKind,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Object name.
    pub name: ObjectName,
    /// The requested change.
    pub action: TextSearchAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterTextSearchStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum TextSearchAction {
    /// `(option = value, ...)`
    Options(Vec<RawOption>),
    /// `ADD MAPPING FOR ... WITH ...`
    AddMapping {
        /// Token types.
        token_types: Vec<Ident>,
        /// Dictionaries.
        dictionaries: Vec<ObjectName>,
    },
    /// `ALTER MAPPING FOR ... WITH ...`
    AlterMapping {
        /// Token types.
        token_types: Vec<Ident>,
        /// Dictionaries.
        dictionaries: Vec<ObjectName>,
    },
    /// `DROP MAPPING [IF EXISTS] FOR ...`
    DropMapping {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// Token types.
        token_types: Vec<Ident>,
    },
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET SCHEMA name`
    SetSchema(Ident),
}

/// A `CREATE STATISTICS` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateStatisticsStmt {
    /// Optional statistics name.
    pub name: Option<ObjectName>,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional statistics kinds.
    pub kinds: Vec<Ident>,
    /// The analyzed expressions.
    pub columns: Vec<Expr>,
    /// The source table.
    pub table: ObjectName,
    /// Source span.
    pub span: Span,
}

/// An `ALTER STATISTICS` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterStatisticsStmt {
    /// Statistics name.
    pub name: ObjectName,
    /// The requested change.
    pub action: AlterStatisticsAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterStatisticsStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterStatisticsAction {
    /// `SET STATISTICS value`
    SetStatistics(Expr),
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET SCHEMA name`
    SetSchema(Ident),
}

/// How a cast is implemented.
#[derive(Debug, Clone, PartialEq)]
pub enum CastMethod {
    /// `WITH FUNCTION name [(types)]`
    Function {
        /// Function name.
        name: ObjectName,
        /// Optional argument types.
        args: Option<Vec<TypeName>>,
    },
    /// `WITHOUT FUNCTION`
    WithoutFunction,
    /// `WITH INOUT`
    WithInout,
}

/// When a cast may be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastContext {
    /// `AS ASSIGNMENT`
    Assignment,
    /// `AS IMPLICIT`
    Implicit,
}

/// A `CREATE CAST` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateCastStmt {
    /// Source type.
    pub source: TypeName,
    /// Target type.
    pub target: TypeName,
    /// Cast implementation.
    pub method: CastMethod,
    /// Optional cast context.
    pub context: Option<CastContext>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE OPERATOR` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOperatorStmt {
    /// Operator name as source text (for example `===` or `@-`).
    pub name: String,
    /// Operator options.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE OPERATOR FAMILY` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOperatorFamilyStmt {
    /// Family name.
    pub name: ObjectName,
    /// Index access method.
    pub method: Ident,
    /// Source span.
    pub span: Span,
}

/// A `CREATE OPERATOR CLASS` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOperatorClassStmt {
    /// Class name.
    pub name: ObjectName,
    /// Whether `DEFAULT` was written.
    pub default: bool,
    /// The data type the class is for.
    pub type_name: TypeName,
    /// Index access method.
    pub method: Ident,
    /// Optional `FAMILY` name.
    pub family: Option<ObjectName>,
    /// The class items.
    pub items: Vec<OperatorClassItem>,
    /// Source span.
    pub span: Span,
}

/// One item of a [`CreateOperatorClassStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum OperatorClassItem {
    /// `OPERATOR strategy name [(types)] [FOR purpose]`
    Operator {
        /// Strategy number.
        number: Expr,
        /// Operator name.
        name: String,
        /// Optional left type.
        left: Option<TypeName>,
        /// Optional right type.
        right: Option<TypeName>,
        /// Optional purpose.
        purpose: Option<OperatorPurpose>,
    },
    /// `FUNCTION support_number [(types)] name`
    Function {
        /// Support number.
        number: Expr,
        /// Optional argument types.
        args: Vec<TypeName>,
        /// Function name.
        name: ObjectName,
    },
    /// `STORAGE type`
    Storage(TypeName),
}

/// The purpose of an operator class operator.
#[derive(Debug, Clone, PartialEq)]
pub enum OperatorPurpose {
    /// `FOR SEARCH`
    Search,
    /// `FOR ORDER BY family`
    OrderBy(ObjectName),
}

/// A `GRANT` or `REVOKE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantStmt {
    /// Whether this is a `REVOKE`.
    pub revoke: bool,
    /// What is granted or revoked.
    pub target: GrantTarget,
    /// Roles receiving or losing the grant.
    pub grantees: Vec<RoleSpec>,
    /// `WITH GRANT OPTION` on a grant, or `GRANT OPTION FOR` on a revoke.
    pub grant_option: bool,
    /// `WITH ADMIN OPTION` on a role grant, or `ADMIN OPTION FOR` on a revoke.
    pub admin_option: bool,
    /// `WITH INHERIT ...` on a role grant, or `INHERIT OPTION FOR`.
    pub inherit_option: Option<bool>,
    /// `WITH SET ...` on a role grant, or `SET OPTION FOR`.
    pub set_option: Option<bool>,
    /// Whether a revoke cascades (`CASCADE`) or is strict (`RESTRICT`).
    pub cascade: bool,
    /// Source span.
    pub span: Span,
}

/// An `ALTER DEFAULT PRIVILEGES` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterDefaultPrivilegesStmt {
    /// Roles whose newly created objects are affected; empty means the
    /// current user.
    pub for_roles: Vec<RoleSpec>,
    /// Schemas whose newly created objects are affected; empty means every
    /// schema.
    pub schemas: Vec<ObjectName>,
    /// Whether this is a `REVOKE`.
    pub revoke: bool,
    /// `WITH GRANT OPTION` on a grant, or `GRANT OPTION FOR` on a revoke.
    pub grant_option: bool,
    /// The privileges; `ALL` appears as a single `ALL` entry.
    pub privileges: Vec<GrantPrivilege>,
    /// The kind of object the defaults apply to.
    pub object_type: DefaultPrivilegeObjectType,
    /// Roles receiving or losing the default privileges.
    pub grantees: Vec<RoleSpec>,
    /// Source span.
    pub span: Span,
}

/// The kind of object an [`AlterDefaultPrivilegesStmt`] applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPrivilegeObjectType {
    /// `ON TABLES`
    Tables,
    /// `ON SEQUENCES`
    Sequences,
    /// `ON FUNCTIONS`
    Functions,
    /// `ON TYPES`
    Types,
    /// `ON SCHEMAS`
    Schemas,
}

/// What a [`GrantStmt`] applies to.
#[derive(Debug, Clone, PartialEq)]
pub enum GrantTarget {
    /// Object privileges.
    Privileges {
        /// The privilege list; an empty list means `ALL`.
        privileges: Vec<GrantPrivilege>,
        /// The objects.
        objects: GrantObjects,
    },
    /// Role membership.
    Roles(Vec<RoleSpec>),
}

/// One privilege in a `GRANT` list, optionally restricted to columns.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantPrivilege {
    /// Upper-case privilege name, or `ALL`.
    pub name: String,
    /// Column list, empty when the privilege applies to the whole object.
    pub columns: Vec<Ident>,
}

/// The objects of a privilege grant.
#[derive(Debug, Clone, PartialEq)]
pub enum GrantObjects {
    /// `ON [TABLE] name, ...`
    Tables(Vec<ObjectName>),
    /// `ON SEQUENCE name, ...`
    Sequences(Vec<ObjectName>),
    /// `ON SCHEMA name, ...`
    Schemas(Vec<ObjectName>),
    /// `ON DATABASE name, ...`
    Databases(Vec<ObjectName>),
    /// `ON FUNCTION name, ...`
    Functions(Vec<ObjectName>),
    /// `ON TYPE name, ...`
    Types(Vec<ObjectName>),
    /// `ON ALL TABLES IN SCHEMA name, ...`
    AllTablesInSchema(Vec<ObjectName>),
    /// `ON ALL SEQUENCES IN SCHEMA name, ...`
    AllSequencesInSchema(Vec<ObjectName>),
    /// `ON ALL FUNCTIONS IN SCHEMA name, ...`
    AllFunctionsInSchema(Vec<ObjectName>),
}

/// One role named in a grant.
#[derive(Debug, Clone, PartialEq)]
pub enum RoleSpec {
    /// `PUBLIC`
    Public,
    /// `CURRENT_USER` / `CURRENT_ROLE`
    CurrentUser,
    /// `SESSION_USER`
    SessionUser,
    /// A named role.
    Name(Ident),
}

/// The target of `ALTER TABLE ... ENABLE/DISABLE TRIGGER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerTarget {
    /// A single trigger by name.
    Name(Ident),
    /// `ALL`: every trigger on the table.
    All,
    /// `USER`: every user-created trigger on the table.
    User,
}

/// How a trigger fires under `session_replication_role`, matching the
/// `pg_trigger.tgenabled` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerFireMode {
    /// `ENABLE TRIGGER`: fires when `session_replication_role` is `origin` or
    /// `local` (`tgenabled = 'O'`).
    Origin,
    /// `DISABLE TRIGGER`: never fires (`tgenabled = 'D'`).
    Disabled,
    /// `ENABLE REPLICA TRIGGER`: fires when `session_replication_role` is
    /// `replica` (`tgenabled = 'R'`).
    Replica,
    /// `ENABLE ALWAYS TRIGGER`: fires in every replication role
    /// (`tgenabled = 'A'`).
    Always,
}

impl TriggerFireMode {
    /// Returns the `pg_trigger.tgenabled` code for this mode.
    #[must_use]
    pub const fn code(self) -> char {
        match self {
            Self::Origin => 'O',
            Self::Disabled => 'D',
            Self::Replica => 'R',
            Self::Always => 'A',
        }
    }

    /// Parses a `pg_trigger.tgenabled` code.
    #[must_use]
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'O' => Some(Self::Origin),
            'D' => Some(Self::Disabled),
            'R' => Some(Self::Replica),
            'A' => Some(Self::Always),
            _ => None,
        }
    }
}

/// An `ALTER TABLE ... ENABLE/FORCE/DISABLE ROW LEVEL SECURITY` action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowSecurityAction {
    /// Whether row security is enabled, or `None` to leave it unchanged.
    pub enable: Option<bool>,
    /// Whether it also applies to the table owner, or `None` unchanged.
    pub force: Option<bool>,
}

/// A `CREATE POLICY` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreatePolicyStmt {
    /// Policy name.
    pub name: Ident,
    /// Table the policy applies to.
    pub table: ObjectName,
    /// `Some(true)` for `PERMISSIVE`, `Some(false)` for `RESTRICTIVE`.
    pub permissive: Option<bool>,
    /// Optional command.
    pub command: Option<PolicyCommand>,
    /// Roles the policy applies to.
    pub roles: Vec<Ident>,
    /// Optional `USING` expression.
    pub using: Option<Expr>,
    /// Optional `WITH CHECK` expression.
    pub with_check: Option<Expr>,
    /// Source span.
    pub span: Span,
}

/// The command a policy applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyCommand {
    /// `ALL`
    All,
    /// `SELECT`
    Select,
    /// `INSERT`
    Insert,
    /// `UPDATE`
    Update,
    /// `DELETE`
    Delete,
}

/// An `ALTER POLICY` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterPolicyStmt {
    /// Policy name.
    pub name: Ident,
    /// Table the policy applies to.
    pub table: ObjectName,
    /// Optional `RENAME TO`.
    pub new_name: Option<Ident>,
    /// Optional new role list.
    pub roles: Option<Vec<Ident>>,
    /// Optional new `USING` expression.
    pub using: Option<Expr>,
    /// Optional new `WITH CHECK` expression.
    pub with_check: Option<Expr>,
    /// Source span.
    pub span: Span,
}

/// A `SECURITY LABEL ON ...` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct SecurityLabelStmt {
    /// Optional `FOR provider`.
    pub provider: Option<Ident>,
    /// Object kind, upper-cased.
    pub object_type: String,
    /// Object name.
    pub object: ObjectName,
    /// The new label; `None` removes it.
    pub label: Option<String>,
    /// Source span.
    pub span: Span,
}

/// The table list of an [`ImportForeignSchemaStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum ImportList {
    /// Import everything.
    All,
    /// `LIMIT TO (...)`
    LimitTo(Vec<Ident>),
    /// `EXCEPT (...)`
    Except(Vec<Ident>),
}

/// An `IMPORT FOREIGN SCHEMA` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportForeignSchemaStmt {
    /// Remote schema name.
    pub remote_schema: Ident,
    /// Foreign server name.
    pub server: Ident,
    /// Local schema name.
    pub local_schema: Ident,
    /// Optional table filter.
    pub list: ImportList,
    /// `OPTIONS (...)`.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE FOREIGN TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateForeignTableStmt {
    /// Table name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Column definitions.
    pub columns: Vec<ColumnDef>,
    /// Table constraints.
    pub constraints: Vec<TableConstraint>,
    /// `LIKE source [INCLUDING ...]` clauses.
    pub like: Vec<TableLikeClause>,
    /// Foreign server name.
    pub server: Ident,
    /// `OPTIONS (...)`.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER DOMAIN` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterDomainStmt {
    /// Domain name.
    pub name: ObjectName,
    /// The requested change.
    pub action: AlterDomainAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterDomainStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterDomainAction {
    /// `SET DEFAULT expr`
    SetDefault(Expr),
    /// `DROP DEFAULT`
    DropDefault,
    /// `SET NOT NULL`
    SetNotNull,
    /// `DROP NOT NULL`
    DropNotNull,
    /// `ADD [CONSTRAINT name] CHECK (expr) [NOT VALID]`
    AddConstraint {
        /// Optional explicit constraint name.
        name: Option<Ident>,
        /// Check expression over `VALUE`.
        expression: Expr,
        /// Whether `NOT VALID` was written.
        not_valid: bool,
    },
    /// `DROP CONSTRAINT [IF EXISTS] name [RESTRICT|CASCADE]`
    DropConstraint {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// Constraint name.
        name: Ident,
        /// Whether `CASCADE` was written.
        cascade: bool,
    },
    /// `RENAME CONSTRAINT old TO new`
    RenameConstraint {
        /// Old constraint name.
        old: Ident,
        /// New constraint name.
        new: Ident,
    },
    /// `VALIDATE CONSTRAINT name`
    ValidateConstraint(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET SCHEMA name`
    SetSchema(Ident),
}

/// An `ALTER TYPE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTypeStmt {
    /// Type name.
    pub name: ObjectName,
    /// The requested change.
    pub action: AlterTypeAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterTypeStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTypeAction {
    /// `ADD VALUE [IF NOT EXISTS] 'label' [BEFORE|AFTER 'label']`
    AddValue {
        /// Whether `IF NOT EXISTS` was written.
        if_not_exists: bool,
        /// The new label.
        value: String,
        /// Optional `(before, neighbour)` placement.
        position: Option<(bool, String)>,
    },
    /// `ALTER ATTRIBUTE name TYPE type`
    AlterAttribute {
        /// Attribute name.
        name: Ident,
        /// New type.
        type_name: TypeName,
    },
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `RENAME ATTRIBUTE old TO new`
    RenameAttribute {
        /// Old name.
        old: Ident,
        /// New name.
        new: Ident,
    },
    /// `ADD ATTRIBUTE name type`
    AddAttribute {
        /// Attribute name.
        name: Ident,
        /// Attribute type.
        type_name: TypeName,
    },
    /// `DROP ATTRIBUTE [IF EXISTS] name`
    DropAttribute {
        /// Whether `IF EXISTS` was written.
        if_exists: bool,
        /// Attribute name.
        name: Ident,
    },
    /// `RENAME VALUE 'old' TO 'new'`
    RenameValue {
        /// Old label.
        old: String,
        /// New label.
        new: String,
    },
    /// `SET SCHEMA name`
    SetSchema(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
}

/// An `ALTER ROLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterRoleStmt {
    /// Role name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterRoleAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterRoleStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterRoleAction {
    /// Role options.
    Options(Vec<RoleOption>),
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `SET parameter TO value`
    Set {
        /// Parameter name.
        name: ObjectName,
        /// New value.
        value: SetValue,
    },
    /// `RESET parameter`
    Reset(ObjectName),
}

/// An `ALTER DATABASE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterDatabaseStmt {
    /// Database name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterDatabaseAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterDatabaseStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterDatabaseAction {
    /// Database options.
    Options(Vec<RawOption>),
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET parameter TO value`
    Set {
        /// Parameter name.
        name: ObjectName,
        /// New value.
        value: SetValue,
    },
    /// `RESET parameter`
    Reset(ObjectName),
    /// `REFRESH COLLATION VERSION`
    RefreshCollation,
    /// `SET TABLESPACE name`
    SetTablespace(ObjectName),
}

/// An `ALTER SCHEMA` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterSchemaStmt {
    /// Schema name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterSchemaAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterSchemaStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterSchemaAction {
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
}

/// The action of an `OPTIONS (...)` entry in `ALTER` statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterOptionAction {
    /// `ADD`
    Add,
    /// `SET`
    Set,
    /// `DROP`
    Drop,
}

/// One `[action] name ['value']` option of an `ALTER ... OPTIONS (...)` list.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterOption {
    /// Optional action word.
    pub action: Option<AlterOptionAction>,
    /// Option name, upper-cased.
    pub name: String,
    /// Option value, if written.
    pub value: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE SERVER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateServerStmt {
    /// Server name.
    pub name: Ident,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional `TYPE '...'`.
    pub server_type: Option<String>,
    /// Optional `VERSION '...'`.
    pub version: Option<String>,
    /// Optional foreign-data wrapper name.
    pub foreign_data_wrapper: Option<ObjectName>,
    /// `OPTIONS (...)`.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER SERVER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterServerStmt {
    /// Server name.
    pub name: Ident,
    /// Optional new `VERSION`.
    pub version: Option<String>,
    /// `OPTIONS (...)` changes.
    pub options: Vec<AlterOption>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE USER MAPPING` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateUserMappingStmt {
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Local user name.
    pub user: Ident,
    /// Foreign server name.
    pub server: Ident,
    /// `OPTIONS (...)`.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER USER MAPPING` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterUserMappingStmt {
    /// Local user name.
    pub user: Ident,
    /// Foreign server name.
    pub server: Ident,
    /// `OPTIONS (...)` changes.
    pub options: Vec<AlterOption>,
    /// Source span.
    pub span: Span,
}

/// The kind of an access method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMethodType {
    /// `TYPE INDEX`
    Index,
    /// `TYPE TABLE`
    Table,
}

/// A `CREATE ACCESS METHOD` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateAccessMethodStmt {
    /// Access method name.
    pub name: Ident,
    /// The access method kind.
    pub method_type: AccessMethodType,
    /// The handler function.
    pub handler: ObjectName,
    /// Source span.
    pub span: Span,
}

/// A `CREATE COLLATION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateCollationStmt {
    /// Collation name.
    pub name: ObjectName,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional `FROM existing` source.
    pub from: Option<ObjectName>,
    /// Parenthesized options.
    pub options: Vec<RawOption>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER COLLATION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterCollationStmt {
    /// Collation name.
    pub name: ObjectName,
    /// The requested change.
    pub action: AlterCollationAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterCollationStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterCollationAction {
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET SCHEMA name`
    SetSchema(Ident),
}

/// A `CREATE CONVERSION` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateConversionStmt {
    /// Conversion name.
    pub name: ObjectName,
    /// Whether `DEFAULT` was written.
    pub default: bool,
    /// Source encoding.
    pub for_encoding: String,
    /// Target encoding.
    pub to_encoding: String,
    /// Conversion function.
    pub function: ObjectName,
    /// Source span.
    pub span: Span,
}

/// A `CREATE LANGUAGE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateLanguageStmt {
    /// Language name.
    pub name: Ident,
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// Whether `TRUSTED` was written.
    pub trusted: bool,
    /// Optional `HANDLER` function.
    pub handler: Option<ObjectName>,
    /// Optional `INLINE` function.
    pub inline: Option<ObjectName>,
    /// Optional `VALIDATOR` function.
    pub validator: Option<ObjectName>,
    /// Source span.
    pub span: Span,
}

/// A function used by a `CREATE TRANSFORM` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformFunction {
    /// Function name.
    pub function: ObjectName,
    /// Optional argument types.
    pub args: Vec<TypeName>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE TRANSFORM` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTransformStmt {
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// The transformed type.
    pub type_name: TypeName,
    /// The language name.
    pub language: Ident,
    /// Optional `FROM SQL WITH FUNCTION ...`.
    pub from_sql: Option<TransformFunction>,
    /// Optional `TO SQL WITH FUNCTION ...`.
    pub to_sql: Option<TransformFunction>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE EVENT TRIGGER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateEventTriggerStmt {
    /// Trigger name.
    pub name: Ident,
    /// The event name.
    pub event: Ident,
    /// Tags from `WHEN TAG IN (...)`.
    pub when_tags: Vec<String>,
    /// The function to run.
    pub function: ObjectName,
    /// Source span.
    pub span: Span,
}

/// An `ALTER EVENT TRIGGER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterEventTriggerStmt {
    /// Trigger name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterEventTriggerAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterEventTriggerStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterEventTriggerAction {
    /// `ENABLE`
    Enable,
    /// `DISABLE`
    Disable,
    /// `ENABLE REPLICA`
    EnableReplica,
    /// `ENABLE ALWAYS`
    EnableAlways,
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
}

/// An `ALTER SYSTEM` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterSystemStmt {
    /// The requested change.
    pub action: AlterSystemAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterSystemStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterSystemAction {
    /// `SET parameter TO value`
    Set {
        /// Parameter name.
        name: ObjectName,
        /// New value.
        value: SetValue,
    },
    /// `RESET parameter`
    Reset(ObjectName),
    /// `RESET ALL`
    ResetAll,
}

/// A `PARTITION OF` clause of `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionOf {
    /// The parent table.
    pub parent: ObjectName,
    /// The partition bound.
    pub bound: PartitionBound,
    /// Source span.
    pub span: Span,
}

/// The bound of a partition.
#[derive(Debug, Clone, PartialEq)]
pub enum PartitionBound {
    /// `FOR VALUES IN (...)`
    In(Vec<Expr>),
    /// `FOR VALUES FROM (...) TO (...)`
    FromTo {
        /// Lower bound values.
        from: Vec<Expr>,
        /// Upper bound values.
        to: Vec<Expr>,
    },
    /// `FOR VALUES WITH (MODULUS n, REMAINDER m)`
    With {
        /// Modulus expression.
        modulus: Box<Expr>,
        /// Remainder expression.
        remainder: Box<Expr>,
    },
    /// `DEFAULT`
    Default,
}

// ---------------------------------------------------------------------------
// Transactions and parameters
// ---------------------------------------------------------------------------

/// A transaction-control statement.
#[derive(Debug, Clone, PartialEq)]
pub struct TransactionStmt {
    /// Which command.
    pub kind: TransactionKind,
    /// Transaction characteristics given to `BEGIN`.
    pub modes: Vec<TransactionMode>,
    /// Savepoint name for `SAVEPOINT`, `RELEASE` and `ROLLBACK TO`.
    pub savepoint: Option<Ident>,
    /// Source span.
    pub span: Span,
}

/// The transaction command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionKind {
    /// `BEGIN`
    Begin,
    /// `COMMIT`
    Commit,
    /// `ROLLBACK`
    Rollback,
    /// `SAVEPOINT name`
    Savepoint,
    /// `RELEASE [SAVEPOINT] name`
    Release,
    /// `ROLLBACK TO [SAVEPOINT] name`
    RollbackTo,
}

/// A transaction characteristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    /// `ISOLATION LEVEL ...`
    IsolationLevel(IsolationLevel),
    /// `READ ONLY`
    ReadOnly,
    /// `READ WRITE`
    ReadWrite,
    /// `DEFERRABLE`
    Deferrable,
    /// `NOT DEFERRABLE`
    NotDeferrable,
}

/// An isolation level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    /// `READ UNCOMMITTED`
    ReadUncommitted,
    /// `READ COMMITTED`
    ReadCommitted,
    /// `REPEATABLE READ`
    RepeatableRead,
    /// `SERIALIZABLE`
    Serializable,
}

/// A `SET` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct SetStmt {
    /// Whether `SET LOCAL` was written.
    pub local: bool,
    /// The parameter name (possibly multi-word, such as `time zone`).
    pub name: ObjectName,
    /// The new value.
    pub value: SetValue,
    /// Source span.
    pub span: Span,
}

/// The value of a [`SetStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum SetValue {
    /// `DEFAULT`
    Default,
    /// `FROM CURRENT`
    FromCurrent,
    /// One or more expressions.
    Values(Vec<Expr>),
    /// `RESET name` (the inverse of `SET`).
    Reset,
}

/// A `SHOW` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ShowStmt {
    /// What to show.
    pub target: ShowTarget,
    /// Source span.
    pub span: Span,
}

/// The target of a [`ShowStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum ShowTarget {
    /// `SHOW ALL`
    All,
    /// `SHOW name`
    Name(ObjectName),
}

// ---------------------------------------------------------------------------
// Utility statements
// ---------------------------------------------------------------------------

/// An `EXPLAIN` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainStmt {
    /// Whether `ANALYZE` was requested.
    pub analyze: bool,
    /// Whether `VERBOSE` was requested.
    pub verbose: bool,
    /// Options given as `EXPLAIN (name value, ...)`.
    pub options: Vec<ExplainOption>,
    /// The explained statement.
    pub statement: Box<Statement>,
    /// Source span.
    pub span: Span,
}

/// One option of an `EXPLAIN ( ... )` list.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainOption {
    /// Option name, upper-cased.
    pub name: String,
    /// Optional raw option value.
    pub value: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `COPY` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyStmt {
    /// Source/target table, absent for `COPY (query) TO ...`.
    pub table: Option<ObjectName>,
    /// Optional column list.
    pub columns: Vec<Ident>,
    /// A parenthesized query source for `COPY (query) TO ...`.
    pub query: Option<Box<SelectStmt>>,
    /// A parenthesized DML statement source for `COPY (INSERT ...) TO ...`.
    pub statement: Option<Box<Statement>>,
    /// Whether `COPY BINARY` was written.
    pub binary: bool,
    /// Copy direction.
    pub direction: CopyDirection,
    /// Where data comes from or goes to.
    pub target: CopyTarget,
    /// Raw copy options.
    pub options: Vec<CopyOption>,
    /// Optional `WHERE` predicate for `COPY ... FROM`.
    pub where_clause: Option<Expr>,
    /// Inline data for `COPY ... FROM STDIN`, terminated in the source by `\.`.
    pub data: Option<String>,
    /// Source span.
    pub span: Span,
}

/// Direction of a [`CopyStmt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyDirection {
    /// `FROM`
    From,
    /// `TO`
    To,
}

/// Data source/target of a [`CopyStmt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyTarget {
    /// `STDIN`
    Stdin,
    /// `STDOUT`
    Stdout,
    /// A file name.
    File(String),
    /// `PROGRAM 'command'`.
    Program(String),
}

/// One raw option of a [`CopyStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct CopyOption {
    /// Option name, upper-cased.
    pub name: String,
    /// Optional option value.
    pub value: Option<CopyOptionValue>,
    /// Source span.
    pub span: Span,
}

/// A value of a [`CopyOption`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyOptionValue {
    /// A bare word (for example `csv` or `true`).
    Word(String),
    /// A quoted string.
    String(String),
    /// A numeric literal, kept as text.
    Number(String),
    /// `*`, as in `FORCE_QUOTE *`.
    Star,
    /// A parenthesized column list.
    Columns(Vec<Ident>),
}

/// A two-phase commit statement: `PREPARE TRANSACTION`, `COMMIT PREPARED`
/// or `ROLLBACK PREPARED`.
#[derive(Debug, Clone, PartialEq)]
pub struct TwoPhaseStmt {
    /// Global transaction identifier.
    pub gid: String,
    /// Source span.
    pub span: Span,
}

/// A `PREPARE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareStmt {
    /// Prepared statement name.
    pub name: Ident,
    /// Optional parameter types.
    pub param_types: Vec<TypeName>,
    /// The statement to prepare.
    pub statement: Box<Statement>,
    /// Source span.
    pub span: Span,
}

/// An `EXECUTE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecuteStmt {
    /// Prepared statement name.
    pub name: Ident,
    /// Parameter expressions.
    pub params: Vec<Expr>,
    /// Source span.
    pub span: Span,
}

/// A `DEALLOCATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DeallocateStmt {
    /// What to deallocate.
    pub target: DeallocateTarget,
    /// Source span.
    pub span: Span,
}

/// The target of a [`DeallocateStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum DeallocateTarget {
    /// `ALL`
    All,
    /// A named prepared statement.
    Name(Ident),
}

/// A `DISCARD` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardStmt {
    /// Which session state to discard.
    pub kind: DiscardKind,
    /// Source span.
    pub span: Span,
}

/// The target of a [`DiscardStmt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardKind {
    /// `DISCARD ALL`
    All,
    /// `DISCARD PLANS`
    Plans,
    /// `DISCARD SEQUENCES`
    Sequences,
    /// `DISCARD TEMP` / `DISCARD TEMPORARY`
    Temp,
}

/// A `LISTEN` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenStmt {
    /// The channel to listen on.
    pub channel: Ident,
    /// Source span.
    pub span: Span,
}

/// An `UNLISTEN` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlistenStmt {
    /// What to stop listening to.
    pub target: UnlistenTarget,
    /// Source span.
    pub span: Span,
}

/// The target of an [`UnlistenStmt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlistenTarget {
    /// `UNLISTEN *` / `UNLISTEN ALL` (all channels).
    All,
    /// A named channel.
    Channel(Ident),
}

/// A `NOTIFY` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyStmt {
    /// The channel to notify.
    pub channel: Ident,
    /// Optional payload string.
    pub payload: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `LOAD` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadStmt {
    /// Shared library file name.
    pub filename: String,
    /// Source span.
    pub span: Span,
}

/// A `VACUUM` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct VacuumStmt {
    /// Whether `FULL` was requested.
    pub full: bool,
    /// Whether `FREEZE` was requested.
    pub freeze: bool,
    /// Whether `VERBOSE` was requested.
    pub verbose: bool,
    /// Whether `ANALYZE` was requested.
    pub analyze: bool,
    /// Tables to vacuum (empty means the whole database).
    pub tables: Vec<VacuumRelation>,
    /// Source span.
    pub span: Span,
}

/// A table (and optional columns) named by `VACUUM`/`ANALYZE`.
#[derive(Debug, Clone, PartialEq)]
pub struct VacuumRelation {
    /// Table name.
    pub table: ObjectName,
    /// Optional column list.
    pub columns: Vec<Ident>,
    /// Source span.
    pub span: Span,
}

/// An `ANALYZE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzeStmt {
    /// Whether `VERBOSE` was requested.
    pub verbose: bool,
    /// Tables to analyze (empty means the whole database).
    pub tables: Vec<VacuumRelation>,
    /// Source span.
    pub span: Span,
}

/// A `CLUSTER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterStmt {
    /// Whether `VERBOSE` was requested.
    pub verbose: bool,
    /// Target table name, if any.
    pub table: Option<ObjectName>,
    /// Target index name, if any (`USING index_name`).
    pub index: Option<ObjectName>,
    /// Source span.
    pub span: Span,
}

/// A `REINDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ReindexStmt {
    /// What kind of object to reindex. `None` means bare `REINDEX`.
    pub target: Option<ReindexTarget>,
    /// Target name.
    pub name: Option<ObjectName>,
    /// Source span.
    pub span: Span,
}

/// The target kind of a [`ReindexStmt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReindexTarget {
    /// `REINDEX INDEX`
    Index,
    /// `REINDEX TABLE`
    Table,
    /// `REINDEX SCHEMA`
    Schema,
    /// `REINDEX DATABASE`
    Database,
    /// `REINDEX SYSTEM`
    System,
}
/// A `COMMENT ON` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CommentStmt {
    /// The object kind, upper-cased (for example `TABLE` or `COLUMN`).
    pub object_type: String,
    /// The object name.
    pub object: ObjectName,
    /// Function-style argument types, when parentheses were written.
    pub arguments: Option<Vec<TypeName>>,
    /// The table named by `ON table` for constraints, triggers, policies and
    /// rules.
    pub on_object: Option<ObjectName>,
    /// The new comment; `None` removes it.
    pub comment: Option<String>,
    /// Source span.
    pub span: Span,
}

/// A `DECLARE` cursor statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclareStmt {
    /// Cursor name.
    pub name: Ident,
    /// Cursor options in source order (`SCROLL`, `WITH HOLD`, ...).
    pub options: Vec<String>,
    /// The query the cursor runs.
    pub query: Box<SelectStmt>,
    /// Source span.
    pub span: Span,
}

/// A `FETCH`, `MOVE` or `CLOSE` cursor command.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorStmt {
    /// `FETCH`, `MOVE` or `CLOSE`.
    pub command: String,
    /// Optional direction and count, kept as written.
    pub direction: Option<String>,
    /// Cursor name; `None` for `CLOSE ALL`.
    pub name: Option<Ident>,
    /// Source span.
    pub span: Span,
}

/// A `DO` anonymous code block.
#[derive(Debug, Clone, PartialEq)]
pub struct DoStmt {
    /// The code body.
    pub code: String,
    /// Optional `LANGUAGE`.
    pub language: Option<Ident>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE DATABASE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateDatabaseStmt {
    /// Database name.
    pub name: Ident,
    /// Raw `name [=] value` options.
    pub options: Vec<StorageParameter>,
    /// Source span.
    pub span: Span,
}

/// A `CREATE TABLESPACE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTablespaceStmt {
    /// Tablespace name.
    pub name: Ident,
    /// `OWNER role`.
    pub owner: Option<Ident>,
    /// `LOCATION 'path'`.
    pub location: Option<String>,
    /// `WITH (...)` options.
    pub options: Vec<StorageParameter>,
    /// Source span.
    pub span: Span,
}

/// An `ALTER TABLESPACE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTablespaceStmt {
    /// Tablespace name.
    pub name: Ident,
    /// The requested change.
    pub action: AlterTablespaceAction,
    /// Source span.
    pub span: Span,
}

/// One action of an [`AlterTablespaceStmt`].
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTablespaceAction {
    /// `RENAME TO name`
    RenameTo(Ident),
    /// `OWNER TO role`
    OwnerTo(Ident),
    /// `SET (options...)`
    SetOptions(Vec<StorageParameter>),
    /// `RESET (options...)`
    ResetOptions(Vec<Ident>),
}

/// A `CREATE FOREIGN DATA WRAPPER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateForeignDataWrapperStmt {
    /// Wrapper name.
    pub name: Ident,
    /// `HANDLER function`.
    pub handler: Option<ObjectName>,
    /// `VALIDATOR function`.
    pub validator: Option<ObjectName>,
    /// `OPTIONS (...)`.
    pub options: Vec<StorageParameter>,
    /// Source span.
    pub span: Span,
}

/// A `CALL` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CallStmt {
    /// Procedure name.
    pub name: ObjectName,
    /// Arguments.
    pub args: Vec<Expr>,
    /// Source span.
    pub span: Span,
}

/// A utility statement kept as source text because its payload is not
/// modelled by the AST.
#[derive(Debug, Clone, PartialEq)]
pub struct UtilityStmt {
    /// Upper-case statement name, such as `CHECKPOINT` or `REINDEX`.
    pub kind: String,
    /// The original statement text.
    pub text: String,
    /// Source span.
    pub span: Span,
}

/// One privilege in a [`GrantStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct Privilege {
    /// Upper-cased privilege name, possibly multiple words.
    pub name: String,
    /// Optional column list.
    pub columns: Vec<Ident>,
    /// Source span.
    pub span: Span,
}

/// One object named by a [`GrantStmt`].
#[derive(Debug, Clone, PartialEq)]
pub struct GrantObject {
    /// Object name.
    pub name: ObjectName,
    /// Function-style argument types, when parentheses were written.
    pub arguments: Option<Vec<TypeName>>,
    /// Source span.
    pub span: Span,
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

/// An expression node with its source span.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    /// What the expression is.
    pub kind: ExprKind,
    /// Source span.
    pub span: Span,
}

/// The kinds of expressions.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// A (possibly qualified) column reference.
    ColumnRef(ColumnRef),
    /// A literal constant.
    Literal(Literal),
    /// `CURRENT_DATE`
    CurrentDate,
    /// `CURRENT_TIME [(p)]`
    CurrentTime(Option<u32>),
    /// `CURRENT_TIMESTAMP [(p)]`
    CurrentTimestamp(Option<u32>),
    /// `LOCALTIME [(p)]`
    LocalTime(Option<u32>),
    /// `LOCALTIMESTAMP [(p)]`
    LocalTimestamp(Option<u32>),
    /// A positional parameter such as `$1`.
    Parameter(u32),
    /// A prefix operator application.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<Expr>,
    },
    /// An infix operator application.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr IS [NOT] NULL`
    IsNull {
        /// The tested expression.
        expr: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr IS [NOT] TRUE/FALSE/UNKNOWN`
    IsBool {
        /// The tested expression.
        expr: Box<Expr>,
        /// `Some(true)`/`Some(false)` for TRUE/FALSE, `None` for UNKNOWN.
        value: Option<bool>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr IS [NOT] DISTINCT FROM expr`
    IsDistinctFrom {
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr IS [NOT] JSON [VALUE|ARRAY|OBJECT|SCALAR] [WITH|WITHOUT UNIQUE KEYS]`
    IsJson {
        /// The tested expression.
        expr: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
        /// The optional top-level JSON type keyword.
        item_type: Option<JsonItemType>,
        /// Whether `WITH UNIQUE KEYS` was written.
        unique_keys: bool,
    },
    /// `expr [NOT] BETWEEN [SYMMETRIC|ASYMMETRIC] low AND high`
    Between {
        /// The tested expression.
        expr: Box<Expr>,
        /// Lower bound.
        low: Box<Expr>,
        /// Upper bound.
        high: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
        /// Whether `SYMMETRIC` was written.
        symmetric: bool,
    },
    /// `expr [NOT] IN (value, ...)`
    InList {
        /// The tested expression.
        expr: Box<Expr>,
        /// The value list.
        list: Vec<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT ...)`
    InSubquery {
        /// The tested expression.
        expr: Box<Expr>,
        /// The subquery.
        subquery: Box<SelectStmt>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr [NOT] LIKE/ILIKE/SIMILAR TO pattern [ESCAPE escape]`
    Like {
        /// The tested expression.
        expr: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// Optional escape expression.
        escape: Option<Box<Expr>>,
        /// Whether the match is case-insensitive (`ILIKE`).
        case_insensitive: bool,
        /// Whether the match is `SIMILAR TO`.
        similar: bool,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// A `CASE` expression.
    Case(CaseExpr),
    /// `expr::type`
    Cast {
        /// The cast expression.
        expr: Box<Expr>,
        /// The target type.
        type_name: TypeName,
    },
    /// `expr[index]` or `expr[lower:upper]`
    Subscript {
        /// The indexed expression.
        expr: Box<Expr>,
        /// Lower bound / index.
        lower: Option<Box<Expr>>,
        /// Upper bound of a slice.
        upper: Option<Box<Expr>>,
        /// Whether this was a slice (`:` present).
        is_slice: bool,
    },
    /// `expr.field`
    FieldAccess {
        /// The composite expression.
        expr: Box<Expr>,
        /// The field name.
        field: Ident,
    },
    /// `expr COLLATE name`
    Collate {
        /// The collated expression.
        expr: Box<Expr>,
        /// The collation name.
        collation: ObjectName,
    },
    /// A function call.
    Function(FunctionCall),
    /// `COALESCE(...)`
    Coalesce(Vec<Expr>),
    /// `NULLIF(left, right)`
    NullIf {
        /// First argument.
        left: Box<Expr>,
        /// Second argument.
        right: Box<Expr>,
    },
    /// `GREATEST(...)`
    Greatest(Vec<Expr>),
    /// `GROUPING(...)`
    Grouping(Vec<Expr>),
    /// `LEAST(...)`
    Least(Vec<Expr>),
    /// An `ARRAY[...]` constructor.
    Array(Vec<Expr>),
    /// `ARRAY(SELECT ...)`
    ArraySubquery(Box<SelectStmt>),
    /// A row constructor, from `ROW(...)` or `(a, b)`.
    Row(Vec<Expr>),
    /// A scalar subquery `(SELECT ...)`.
    Subquery(Box<SelectStmt>),
    /// `EXISTS (SELECT ...)`
    Exists(Box<SelectStmt>),
    /// `expr op ANY/ALL/SOME (...)`.
    AnyAll(AnyAllExpr),
    /// A parenthesized expression, preserving grouping explicitly.
    Nested(Box<Expr>),
    /// An `INTERVAL` literal.
    Interval(IntervalLiteral),
    /// A typed string literal such as `DATE '2020-01-01'`.
    TypedLiteral(TypedLiteral),
    /// A SQL/JSON function such as `JSON_VALUE(...)`.
    JsonFunction(Box<JsonFunction>),
    /// A `JSON_TABLE(...)` expression.
    JsonTable(Box<JsonTableExpr>),
    /// The `DEFAULT` keyword in `INSERT`/`UPDATE`.
    Default,
    /// An error placeholder produced during parser recovery.
    Error,
}

/// The top-level JSON type of an `expr IS JSON` predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonItemType {
    /// `IS JSON VALUE`
    Value,
    /// `IS JSON ARRAY`
    Array,
    /// `IS JSON OBJECT`
    Object,
    /// `IS JSON SCALAR`
    Scalar,
}

/// An `INTERVAL` literal, for example `INTERVAL '1 day'` or
/// `INTERVAL '1' DAY TO SECOND(3)`.
#[derive(Debug, Clone, PartialEq)]
pub struct IntervalLiteral {
    /// The interval text from the string literal.
    pub value: String,
    /// Field words written after the string, upper-cased (for example
    /// `["DAY", "TO", "SECOND"]`).
    pub fields: Vec<String>,
    /// Optional fractional-seconds precision.
    pub precision: Option<Box<Expr>>,
    /// Source span.
    pub span: Span,
}

/// A typed string literal such as `DATE '2020-01-01'` or
/// `TIMESTAMP WITH TIME ZONE '...'`.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedLiteral {
    /// The type words (for example `["timestamp", "with", "time", "zone"]`).
    pub type_name: TypeName,
    /// The literal text.
    pub value: String,
    /// Source span.
    pub span: Span,
}

/// The kind of a [`JsonFunction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonFunctionKind {
    /// `JSON_EXISTS`
    Exists,
    /// `JSON_VALUE`
    Value,
    /// `JSON_QUERY`
    Query,
}

/// A SQL/JSON function expression.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonFunction {
    /// Which function.
    pub kind: JsonFunctionKind,
    /// The context expression.
    pub context: Box<Expr>,
    /// The path expression.
    pub path: Box<Expr>,
    /// Optional `RETURNING type`.
    pub returning: Option<TypeName>,
    /// Whether `FORMAT JSON` was written.
    pub format_json: bool,
    /// Optional `... ON EMPTY` behavior.
    pub on_empty: Option<JsonBehavior>,
    /// Optional `... ON ERROR` behavior.
    pub on_error: Option<JsonBehavior>,
    /// Source span.
    pub span: Span,
}

/// A JSON behavior used by `ON EMPTY`/`ON ERROR`.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonBehavior {
    /// What to do.
    pub kind: JsonBehaviorKind,
    /// The expression of a `DEFAULT` behavior.
    pub expr: Option<Box<Expr>>,
    /// Source span.
    pub span: Span,
}

/// The kinds of [`JsonBehavior`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonBehaviorKind {
    /// `ERROR`
    Error,
    /// `NULL`
    Null,
    /// `DEFAULT expression`
    Default,
    /// `EMPTY`
    Empty,
    /// `EMPTY ARRAY`
    EmptyArray,
    /// `EMPTY OBJECT`
    EmptyObject,
    /// `TRUE`
    True,
    /// `FALSE`
    False,
    /// `UNKNOWN`
    Unknown,
}

/// A `JSON_TABLE(...)` expression.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonTableExpr {
    /// The context expression.
    pub context: Box<Expr>,
    /// The row path expression.
    pub path: Box<Expr>,
    /// The `COLUMNS (...)` definitions.
    pub columns: Vec<JsonTableColumn>,
    /// Optional `... ON ERROR` behavior.
    pub on_error: Option<JsonBehavior>,
    /// Source span.
    pub span: Span,
}

/// One column definition of a [`JsonTableExpr`].
#[derive(Debug, Clone, PartialEq)]
pub struct JsonTableColumn {
    /// Column name.
    pub name: Ident,
    /// Column type, absent for `FOR ORDINALITY`.
    pub type_name: Option<TypeName>,
    /// Optional `PATH` expression.
    pub path: Option<Expr>,
    /// Whether this is a `FOR ORDINALITY` column.
    pub ordinality: bool,
    /// Optional `... ON EMPTY` behavior.
    pub on_empty: Option<JsonBehavior>,
    /// Optional `... ON ERROR` behavior.
    pub on_error: Option<JsonBehavior>,
    /// Source span.
    pub span: Span,
}

/// A column reference with one or more dot-separated parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    /// The name parts, for example `["t", "col"]`.
    pub parts: Vec<Ident>,
}

/// A literal constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    /// A string literal (already unescaped).
    String(String),
    /// A numeric literal, kept as source text.
    Number(String),
    /// `TRUE` or `FALSE`.
    Boolean(bool),
    /// `NULL`.
    Null,
    /// A `B'...'` bit-string literal.
    BitString(String),
    /// An `X'...'` hexadecimal string literal.
    HexString(String),
}

/// A prefix operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnaryOp {
    /// Unary `+`
    Plus,
    /// Unary `-`
    Minus,
    /// `NOT`
    Not,
    /// Any other prefix operator, such as `@` or `~`.
    Other(String),
}

/// An infix operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryOp {
    /// `OR`
    Or,
    /// `AND`
    And,
    /// `=`
    Eq,
    /// `<>` or `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
    /// `^`
    Exp,
    /// `LIKE` or `~~`
    Like,
    /// `NOT LIKE` or `!~~`
    NotLike,
    /// `ILIKE` or `~~*`
    ILike,
    /// `NOT ILIKE` or `!~~*`
    NotILike,
    /// `SIMILAR TO`
    SimilarTo,
    /// `NOT SIMILAR TO`
    NotSimilarTo,
    /// Any other operator, kept as its source spelling.
    Other(String),
}

/// A function call.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionCall {
    /// Function name.
    pub name: ObjectName,
    /// Arguments.
    pub args: Vec<FunctionArg>,
    /// Whether `DISTINCT` was written.
    pub distinct: bool,
    /// Whether the argument was `*`.
    pub star: bool,
    /// Whether the last argument was prefixed with `VARIADIC`.
    pub variadic: bool,
    /// `ORDER BY` inside the argument list.
    pub order_by: Vec<OrderByItem>,
    /// `WITHIN GROUP (ORDER BY ...)` items of an ordered-set aggregate.
    pub within_group: Vec<OrderByItem>,
    /// `FILTER (WHERE ...)`.
    pub filter: Option<Box<Expr>>,
    /// `OVER` window specification or window name.
    pub over: Option<Box<WindowRef>>,
    /// Source span.
    pub span: Span,
}

/// The argument of an `OVER` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowRef {
    /// `OVER window_name`.
    Named(Ident),
    /// `OVER ( ... )`.
    Spec(WindowSpec),
}

/// A window specification inside `OVER (...)` or `WINDOW name AS (...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    /// An optional existing window name this specification extends.
    pub base: Option<Ident>,
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` items.
    pub order_by: Vec<OrderByItem>,
    /// Optional frame clause.
    pub frame: Option<WindowFrame>,
    /// Source span.
    pub span: Span,
}

/// A window frame clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// Frame mode.
    pub mode: FrameMode,
    /// Frame start.
    pub start: FrameBound,
    /// Frame end (present when `BETWEEN ... AND ...` was written).
    pub end: Option<FrameBound>,
    /// Optional `EXCLUDE` clause.
    pub exclusion: Option<FrameExclusion>,
    /// Source span.
    pub span: Span,
}

/// The mode of a [`WindowFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    /// `ROWS`
    Rows,
    /// `RANGE`
    Range,
    /// `GROUPS`
    Groups,
}

/// One bound of a [`WindowFrame`].
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`
    UnboundedPreceding,
    /// `n PRECEDING`
    Preceding(Box<Expr>),
    /// `CURRENT ROW`
    CurrentRow,
    /// `n FOLLOWING`
    Following(Box<Expr>),
    /// `UNBOUNDED FOLLOWING`
    UnboundedFollowing,
}

/// An `EXCLUDE` clause of a [`WindowFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExclusion {
    /// `EXCLUDE CURRENT ROW`
    CurrentRow,
    /// `EXCLUDE GROUP`
    Group,
    /// `EXCLUDE TIES`
    Ties,
    /// `EXCLUDE NO OTHERS`
    NoOthers,
}

/// A named window from a `WINDOW` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedWindow {
    /// The window name.
    pub name: Ident,
    /// The window specification.
    pub spec: WindowSpec,
    /// Source span.
    pub span: Span,
}

/// One function argument.
#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArg {
    /// A positional expression argument.
    Expr(Expr),
    /// A named expression argument (`name => value` or `name := value`).
    Named {
        /// Parameter name.
        name: Ident,
        /// Argument value.
        value: Expr,
    },
}

impl FunctionArg {
    /// Returns the argument's expression, whether it was written positionally
    /// or by name.
    #[must_use]
    pub fn expr(&self) -> &Expr {
        match self {
            Self::Expr(expr) | Self::Named { value: expr, .. } => expr,
        }
    }

    /// Returns a mutable reference to the argument's expression.
    pub fn expr_mut(&mut self) -> &mut Expr {
        match self {
            Self::Expr(expr) | Self::Named { value: expr, .. } => expr,
        }
    }

    /// Returns the parameter name when the argument uses named notation.
    #[must_use]
    pub fn name(&self) -> Option<&Ident> {
        match self {
            Self::Expr(_) => None,
            Self::Named { name, .. } => Some(name),
        }
    }

    /// Consumes the argument and returns its expression.
    #[must_use]
    pub fn into_expr(self) -> Expr {
        match self {
            Self::Expr(expr) | Self::Named { value: expr, .. } => expr,
        }
    }
}

/// Why named function arguments could not be matched to parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionArgError {
    /// A positional argument appears after a named argument.
    PositionalAfterNamed,
    /// A parameter name is supplied more than once.
    DuplicateName(String),
    /// A named argument does not match any parameter.
    UnknownName(String),
    /// More arguments were supplied than there are parameters.
    TooManyArguments,
    /// A parameter before a supplied argument is missing.
    MissingArgument(usize),
}

/// Converts a function argument list to positional order using the parameter
/// names of the function.
///
/// Returns `Ok(None)` when every argument is already positional. Positional
/// arguments must precede named ones, and a supplied named argument cannot
/// skip over an earlier parameter.
///
/// # Errors
///
/// Returns a [`FunctionArgError`] when the arguments cannot be matched to
/// `parameter_names`.
pub fn resolve_function_arguments(
    args: &[FunctionArg],
    parameter_names: &[&str],
) -> Result<Option<Vec<FunctionArg>>, FunctionArgError> {
    if !args
        .iter()
        .any(|arg| matches!(arg, FunctionArg::Named { .. }))
    {
        return Ok(None);
    }
    let mut slots: Vec<Option<Expr>> = vec![None; parameter_names.len()];
    let mut next_positional = 0usize;
    let mut named_seen = false;
    for arg in args {
        match arg {
            FunctionArg::Expr(expr) => {
                if named_seen {
                    return Err(FunctionArgError::PositionalAfterNamed);
                }
                if next_positional >= parameter_names.len() {
                    return Err(FunctionArgError::TooManyArguments);
                }
                slots[next_positional] = Some(expr.clone());
                next_positional += 1;
            }
            FunctionArg::Named { name, value } => {
                named_seen = true;
                let index = parameter_names
                    .iter()
                    .position(|candidate| *candidate == name.value)
                    .ok_or_else(|| FunctionArgError::UnknownName(name.value.clone()))?;
                if slots[index].is_some() {
                    return Err(FunctionArgError::DuplicateName(name.value.clone()));
                }
                slots[index] = Some(value.clone());
            }
        }
    }
    let Some(last) = slots.iter().rposition(Option::is_some) else {
        return Ok(Some(Vec::new()));
    };
    let mut out = Vec::with_capacity(last + 1);
    for (index, slot) in slots.into_iter().enumerate().take(last + 1) {
        match slot {
            Some(expr) => out.push(FunctionArg::Expr(expr)),
            None => return Err(FunctionArgError::MissingArgument(index)),
        }
    }
    Ok(Some(out))
}

/// A `CASE` expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseExpr {
    /// The optional operand of the simple form `CASE operand WHEN ...`.
    pub operand: Option<Box<Expr>>,
    /// The `WHEN ... THEN ...` clauses.
    pub whens: Vec<WhenClause>,
    /// The optional `ELSE` result.
    pub else_result: Option<Box<Expr>>,
}

/// One `WHEN condition THEN result` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WhenClause {
    /// The condition (or value, for the simple form).
    pub condition: Expr,
    /// The result.
    pub result: Expr,
    /// Source span.
    pub span: Span,
}

/// An `ANY`/`ALL`/`SOME` comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct AnyAllExpr {
    /// The left operand of the comparison.
    pub left: Box<Expr>,
    /// The comparison operator.
    pub op: BinaryOp,
    /// The quantifier.
    pub quantifier: Quantifier,
    /// The right-hand side.
    pub right: AnyAllRight,
}

/// A comparison quantifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    /// `ANY`
    Any,
    /// `ALL`
    All,
    /// `SOME`
    Some,
}

/// The right-hand side of an [`AnyAllExpr`].
#[derive(Debug, Clone, PartialEq)]
pub enum AnyAllRight {
    /// An array-valued expression.
    Array(Box<Expr>),
    /// A subquery.
    Subquery(Box<SelectStmt>),
}
