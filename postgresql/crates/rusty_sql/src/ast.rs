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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alias {
    /// The alias name.
    pub name: Ident,
    /// Optional parenthesized column aliases.
    pub columns: Vec<Ident>,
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
    /// A `CREATE INDEX`.
    CreateIndex(CreateIndexStmt),
    /// A `DROP` of one or more objects.
    Drop(DropStmt),
    /// An `ALTER TABLE`.
    AlterTable(AlterTableStmt),
    /// A `TRUNCATE`.
    Truncate(TruncateStmt),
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
    /// An `EXECUTE`.
    Execute(ExecuteStmt),
    /// A `DEALLOCATE`.
    Deallocate(DeallocateStmt),
    /// A `VACUUM`.
    Vacuum(VacuumStmt),
    /// An `ANALYZE`.
    Analyze(AnalyzeStmt),
    /// A `COMMENT ON`.
    Comment(CommentStmt),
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
            Self::CreateIndex(stmt) => stmt.span,
            Self::Drop(stmt) => stmt.span,
            Self::AlterTable(stmt) => stmt.span,
            Self::Truncate(stmt) => stmt.span,
            Self::Transaction(stmt) => stmt.span,
            Self::Set(stmt) => stmt.span,
            Self::Show(stmt) => stmt.span,
            Self::Explain(stmt) => stmt.span,
            Self::Copy(stmt) => stmt.span,
            Self::Prepare(stmt) => stmt.span,
            Self::Execute(stmt) => stmt.span,
            Self::Deallocate(stmt) => stmt.span,
            Self::Vacuum(stmt) => stmt.span,
            Self::Analyze(stmt) => stmt.span,
            Self::Comment(stmt) => stmt.span,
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

/// The body of a query: either a simple select or a set operation.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectBody {
    /// A single `SELECT` with a target list and clauses.
    Simple(Box<SimpleSelect>),
    /// A `UNION`/`INTERSECT`/`EXCEPT` combination.
    SetOp(Box<SetOperation>),
    /// A parenthesized query, preserving its own `ORDER BY`/`LIMIT`.
    Nested(Box<SelectStmt>),
}

impl SelectBody {
    /// Returns the source span of the body.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Simple(select) => select.span,
            Self::SetOp(op) => op.span,
            Self::Nested(query) => query.span,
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
}

impl FromRelation {
    /// Returns the source span of the relation.
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Table { name, .. } => name.span,
            Self::Subquery { query, .. } => query.span,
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
    /// `ON CONFLICT ON CONSTRAINT name`.
    Constraint(Ident),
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
    /// The new value.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// An `UPDATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    /// An optional leading `WITH` clause.
    pub with: Option<WithClause>,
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
    /// Source span.
    pub span: Span,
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
    /// `UNIQUE (columns)`
    Unique(Vec<Ident>),
    /// `CHECK (expression)`
    Check(Expr),
    /// `FOREIGN KEY (columns) REFERENCES ...`
    ForeignKey {
        /// Local columns.
        columns: Vec<Ident>,
        /// The referenced table and columns.
        references: Reference,
    },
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
    /// The indexed table.
    pub table: ObjectName,
    /// Optional access method from `USING`.
    pub method: Option<Ident>,
    /// The indexed expressions.
    pub columns: Vec<IndexColumn>,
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
}

/// An `ALTER TABLE` statement (a stub covering common actions).
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTableStmt {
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
}

/// A `TRUNCATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncateStmt {
    /// The tables to truncate.
    pub tables: Vec<ObjectName>,
    /// `Some(true)` for `RESTART IDENTITY`, `Some(false)` for
    /// `CONTINUE IDENTITY`, `None` when not written.
    pub restart_identity: Option<bool>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// Source span.
    pub span: Span,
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
    /// Copy direction.
    pub direction: CopyDirection,
    /// Where data comes from or goes to.
    pub target: CopyTarget,
    /// Raw copy options.
    pub options: Vec<CopyOption>,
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

/// A `COMMENT ON` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CommentStmt {
    /// The object kind, upper-cased (for example `TABLE` or `COLUMN`).
    pub object_type: String,
    /// The object name.
    pub object: ObjectName,
    /// The new comment; `None` removes it.
    pub comment: Option<String>,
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
    /// `expr [NOT] LIKE/ILIKE pattern [ESCAPE escape]`
    Like {
        /// The tested expression.
        expr: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// Optional escape expression.
        escape: Option<Box<Expr>>,
        /// Whether the match is case-insensitive (`ILIKE`).
        case_insensitive: bool,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// Unary `+`
    Plus,
    /// Unary `-`
    Minus,
    /// `NOT`
    Not,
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
    /// `ORDER BY` inside the argument list.
    pub order_by: Vec<OrderByItem>,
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
