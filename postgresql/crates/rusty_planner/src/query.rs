//! The resolved query tree produced by analysis.
//!
//! This is the planner's `Query` analogue: names are resolved against the
//! catalog, every column reference is a [`Var`] carrying its range-table
//! index, attribute number and type OID, and every expression has a type.
//! The tree is still logical (no join order or access path); [`crate::planner`]
//! turns it into a [`crate::plan::Plan`].

use rusty_catalog::{Oid, RelKind};
use rusty_types::oid::OID_BOOL;

use crate::types::OID_RECORD;

/// One entry of a query's range table: a relation in the `FROM`/`USING`
/// clause with its effective alias and resolved columns.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeTblEntry {
    /// 1-based range-table index used by [`Var::varno`].
    pub rte_index: usize,
    /// Effective alias: the explicit alias, or the relation name.
    pub alias: String,
    /// The catalog relation name (never aliased).
    pub relation_name: String,
    /// The schema name the relation lives in.
    pub namespace_name: String,
    /// Relation OID (`pg_class.oid`).
    pub relation_oid: Oid,
    /// What kind of relation this is.
    pub relkind: RelKind,
    /// Columns visible through this entry, in attribute-number order.
    pub columns: Vec<ResolvedColumn>,
    /// When this entry is a subquery in `FROM`, its analyzed query.
    pub subquery: Option<Box<SelectQuery>>,
    /// When this entry scans a common table expression, its metadata.
    pub cte: Option<CteRef>,
    /// When this entry scans set-returning functions in `FROM`, the calls.
    pub function: Option<FromFunction>,
}

/// One analyzed JSON record conversion call.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonRecordCall {
    /// Which conversion is performed.
    pub kind: rusty_funcs::JsonRecordKind,
    /// Whether the JSON argument is the binary (`jsonb`) form.
    pub is_jsonb: bool,
    /// Base record for `*populate_record*` calls.
    pub base: Option<Box<Expr>>,
    /// JSON/JSONB argument.
    pub json: Box<Expr>,
    /// Target fields in output order.
    pub fields: Vec<rusty_funcs::RecordField>,
}

/// One analyzed set-returning function call in a `FROM` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct FromFunctionCall {
    /// Function name (the unqualified basename).
    pub name: String,
    /// Analyzed argument expressions.
    pub args: Vec<Expr>,
    /// JSON record conversion when this call is one of the record functions.
    pub record: Option<JsonRecordCall>,
}

/// A `FROM` item that scans one or more set-returning function calls at
/// execution time.
#[derive(Debug, Clone, PartialEq)]
pub struct FromFunction {
    /// The function calls, in `ROWS FROM` order.
    pub functions: Vec<FromFunctionCall>,
    /// Whether `WITH ORDINALITY` was written.
    pub with_ordinality: bool,
}

/// A reference from a range-table entry to a common table expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CteRef {
    /// Position of the CTE in the query's CTE list.
    pub index: usize,
    /// CTE name.
    pub name: String,
    /// Whether the CTE is materialized rather than inlined.
    pub materialized: bool,
    /// Whether the CTE is recursive.
    pub recursive: bool,
    /// Whether this reference is the recursive term's scan of its own
    /// working table.
    pub self_reference: bool,
}

/// One analyzed common table expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CteQuery {
    /// Position in the query's CTE list.
    pub index: usize,
    /// CTE name.
    pub name: String,
    /// Output columns (declared aliases or the query's target list).
    pub columns: Vec<ResolvedColumn>,
    /// The analyzed CTE body.
    pub query: Box<SelectQuery>,
    /// Whether the CTE is materialized.
    pub materialized: bool,
    /// Explicit `MATERIALIZED`/`NOT MATERIALIZED` hint, if written.
    pub explicit: Option<bool>,
    /// Whether the CTE is recursive.
    pub recursive: bool,
    /// Whether this entry exposes only the seed query while analyzing the
    /// recursive term.
    pub seed_only: bool,
    /// How many times the CTE is referenced in the query.
    pub references: usize,
}

impl RangeTblEntry {
    /// Looks up a column by its stored name.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&ResolvedColumn> {
        self.columns.iter().find(|column| column.name == name)
    }
}

/// A column bound to its relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedColumn {
    /// Column name (`pg_attribute.attname`), after any column alias list.
    pub name: String,
    /// Attribute number (`pg_attribute.attnum`).
    pub attnum: i16,
    /// Type OID (`pg_attribute.atttypid`).
    pub type_oid: u32,
    /// Whether the column is declared `NOT NULL`.
    pub not_null: bool,
    /// Hidden from `*` expansion and unqualified lookup (the right column of a
    /// `JOIN ... USING`).
    pub hidden_from_star: bool,
}

/// A reference to a column of a range-table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Var {
    /// 1-based range-table index.
    pub varno: usize,
    /// Attribute number within that relation.
    pub varattno: i16,
    /// Relation alias, kept for `EXPLAIN` and error messages.
    pub relation: String,
    /// Column name, kept for `EXPLAIN` and error messages.
    pub name: String,
    /// Type OID of the column.
    pub var_type: u32,
    /// Number of query levels up this reference points: `0` for the current
    /// query, `1` for the immediately enclosing query, and so on.
    pub varlevelsup: usize,
}

/// The value of a literal constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstValue {
    /// A string literal, already unescaped.
    String(String),
    /// A numeric literal, kept as source text.
    Number(String),
    /// `TRUE`/`FALSE`.
    Boolean(bool),
    /// `NULL`.
    Null,
}

/// A typed literal constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Const {
    /// The literal value.
    pub value: ConstValue,
    /// Its resolved type OID (`unknown` before coercion).
    pub const_type: u32,
}

/// A positional parameter such as `$1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// 1-based parameter number.
    pub number: u32,
    /// Type OID, `unknown` until it is inferred from context.
    pub param_type: u32,
}

/// A binary operator known to the planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// `=`
    Eq,
    /// `<>`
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
    /// `LIKE` / `~~`
    Like,
    /// `NOT LIKE` / `!~~`
    NotLike,
    /// `ILIKE` / `~~*`
    ILike,
    /// `NOT ILIKE` / `!~~*`
    NotILike,
    /// `SIMILAR TO`
    SimilarTo,
    /// `NOT SIMILAR TO`
    NotSimilarTo,
    /// `~`
    Regex,
    /// `~*`
    IRegex,
    /// `!~`
    NotRegex,
    /// `!~*`
    NotIRegex,
}

impl OpKind {
    /// Returns the SQL spelling of the operator.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::NotEq => "<>",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Exp => "^",
            Self::Like => "~~",
            Self::NotLike => "!~~",
            Self::ILike => "~~*",
            Self::NotILike => "!~~*",
            Self::SimilarTo => "SIMILAR TO",
            Self::NotSimilarTo => "NOT SIMILAR TO",
            Self::Regex => "~",
            Self::IRegex => "~*",
            Self::NotRegex => "!~",
            Self::NotIRegex => "!~*",
        }
    }

    /// Returns the registry function implementing a pattern or regex operator.
    #[must_use]
    pub const fn pattern_function(self) -> Option<&'static str> {
        match self {
            Self::Like => Some("textlike"),
            Self::NotLike => Some("textnlike"),
            Self::ILike => Some("texticlike"),
            Self::NotILike => Some("texticnlike"),
            Self::SimilarTo => Some("similar_to"),
            Self::NotSimilarTo => Some("notsimilar_to"),
            Self::Regex => Some("textregexeq"),
            Self::IRegex => Some("texticregexeq"),
            Self::NotRegex => Some("textregexne"),
            Self::NotIRegex => Some("texticregexne"),
            _ => None,
        }
    }

    /// Returns `true` for the comparison operators.
    #[must_use]
    pub const fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::NotEq | Self::Lt | Self::LtEq | Self::Gt | Self::GtEq
        )
    }

    /// Returns `true` for `=` and `<>`.
    #[must_use]
    pub const fn is_equality(self) -> bool {
        matches!(self, Self::Eq | Self::NotEq)
    }
}

/// A prefix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryKind {
    /// Unary `+`
    Plus,
    /// Unary `-`
    Minus,
    /// `NOT`
    Not,
}

impl UnaryKind {
    /// Returns the SQL spelling.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Not => "NOT",
        }
    }
}

/// A boolean connective.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolOp {
    /// `AND`
    And,
    /// `OR`
    Or,
}

impl BoolOp {
    /// Returns the SQL keyword.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::And => "AND",
            Self::Or => "OR",
        }
    }
}

/// A resolved aggregate call.
///
/// For an ordered-set aggregate written with `WITHIN GROUP (ORDER BY ...)`,
/// `args` holds the `WITHIN GROUP` expressions followed by the direct
/// arguments (the shape the executor's aggregate implementations expect), and
/// `within_group` keeps the resolved `ORDER BY` items with their direction and
/// NULL placement.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateExpr {
    /// Normalized aggregate name (`count`, `sum`, ...).
    pub name: String,
    /// Argument expressions (`count(*)` has none and sets `star`).
    pub args: Vec<Expr>,
    /// Whether `DISTINCT` was written.
    pub distinct: bool,
    /// Optional `FILTER (WHERE ...)`.
    pub filter: Option<Box<Expr>>,
    /// `ORDER BY` inside the aggregate argument list or `WITHIN GROUP`.
    pub order_by: Vec<SortGroupClause>,
    /// Whether this is `count(*)`.
    pub star: bool,
    /// `WITHIN GROUP (ORDER BY ...)` items of an ordered-set aggregate.
    pub within_group: Vec<SortGroupClause>,
    /// Result type OID.
    pub result_type: u32,
}

/// A resolved expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A column reference.
    Var(Var),
    /// A literal.
    Const(Const),
    /// A positional parameter.
    Param(Param),
    /// A binary operator application.
    Op {
        /// The operator.
        op: OpKind,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// A prefix operator application.
    Unary {
        /// The operator.
        op: UnaryKind,
        /// Operand.
        expr: Box<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// A flattened `AND`/`OR` of two or more arguments.
    Bool {
        /// Which connective.
        op: BoolOp,
        /// Operands.
        args: Vec<Expr>,
    },
    /// `NOT expr`.
    Not(Box<Expr>),
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// Tested expression.
        expr: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr IS [NOT] TRUE/FALSE/UNKNOWN`.
    IsBool {
        /// Tested expression.
        expr: Box<Expr>,
        /// `Some(true)`/`Some(false)` for TRUE/FALSE, `None` for UNKNOWN.
        value: Option<bool>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr IS [NOT] DISTINCT FROM expr`.
    IsDistinctFrom {
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// Tested expression.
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
    /// `expr [NOT] IN (list)`.
    InList {
        /// Tested expression.
        expr: Box<Expr>,
        /// List elements.
        list: Vec<Expr>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `expr[index]` or `expr[lower:upper]`.
    Subscript {
        /// The indexed expression.
        expr: Box<Expr>,
        /// Lower bound or index.
        lower: Option<Box<Expr>>,
        /// Upper bound of a slice.
        upper: Option<Box<Expr>>,
        /// Whether this is a slice (`:` present).
        is_slice: bool,
        /// Result type OID.
        result_type: u32,
    },
    /// `expr [NOT] LIKE/ILIKE/SIMILAR TO pattern [ESCAPE escape]`.
    Like {
        /// Tested expression.
        expr: Box<Expr>,
        /// Pattern.
        pattern: Box<Expr>,
        /// Optional escape expression.
        escape: Option<Box<Expr>>,
        /// Whether the match ignores case (`ILIKE`).
        case_insensitive: bool,
        /// Whether the match is `SIMILAR TO`.
        similar: bool,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// An explicit or implicit cast.
    Cast {
        /// The cast expression.
        expr: Box<Expr>,
        /// Target type OID.
        target_type: u32,
        /// Type modifier, or `-1` when the cast has no modifier.
        typmod: i32,
    },
    /// A scalar function call.
    Func {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// A JSON record conversion (`json[b]_populate_record[set]`,
    /// `json[b]_to_record[set]` or `jsonb_populate_record_valid`).
    JsonRecord {
        /// Conversion kind, arguments and target fields.
        call: JsonRecordCall,
        /// Result type OID.
        result_type: u32,
    },
    /// An aggregate call.
    Aggregate(AggregateExpr),
    /// A `CASE` expression.
    Case {
        /// The optional operand of the simple form.
        operand: Option<Box<Expr>>,
        /// `WHEN value THEN result` pairs.
        whens: Vec<(Expr, Expr)>,
        /// Optional `ELSE`.
        else_result: Option<Box<Expr>>,
        /// Result type OID.
        result_type: u32,
    },
    /// `COALESCE(...)`.
    Coalesce {
        /// Arguments.
        args: Vec<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// `NULLIF(left, right)`.
    NullIf {
        /// First argument.
        left: Box<Expr>,
        /// Second argument.
        right: Box<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// `GREATEST(...)`.
    Greatest {
        /// Arguments.
        args: Vec<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// `LEAST(...)`.
    Least {
        /// Arguments.
        args: Vec<Expr>,
        /// Result type OID.
        result_type: u32,
    },
    /// A row constructor.
    Row(Vec<Expr>),
    /// A composite value built from field expressions.
    Composite {
        /// Field expressions, in attribute order.
        fields: Vec<Expr>,
        /// Result type OID (the composite type).
        result_type: u32,
    },
    /// Access to one field of a composite value.
    FieldAccess {
        /// The composite expression.
        expr: Box<Expr>,
        /// Zero-based field index.
        index: usize,
        /// Field name, kept for `EXPLAIN` and error messages.
        field: String,
        /// Result type OID.
        result_type: u32,
    },
    /// An `ARRAY[...]` constructor.
    Array {
        /// Elements.
        elements: Vec<Expr>,
        /// Element type OID (also used as the expression type until array
        /// type OIDs are modeled).
        element_type: u32,
    },
    /// A scalar subquery `(SELECT ...)`.
    ScalarSubquery(Box<SelectQuery>),
    /// An `ARRAY(SELECT ...)` constructor.
    ArraySubquery(Box<SelectQuery>),
    /// `EXISTS (SELECT ...)`.
    Exists(Box<SelectQuery>),
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        /// Tested expression.
        expr: Box<Expr>,
        /// The subquery.
        subquery: Box<SelectQuery>,
        /// Whether `NOT` was written.
        negated: bool,
    },
    /// `left op ANY/ALL (SELECT ...)`.
    AnyAllSubquery {
        /// The comparison operator.
        op: OpKind,
        /// The quantifier.
        quantifier: AnyAllQuantifier,
        /// Left operand.
        left: Box<Expr>,
        /// The subquery.
        subquery: Box<SelectQuery>,
    },
    /// `left op ANY/ALL (array)`.
    AnyAllArray {
        /// The comparison operator.
        op: OpKind,
        /// The quantifier.
        quantifier: AnyAllQuantifier,
        /// Left operand.
        left: Box<Expr>,
        /// The array expression.
        array: Box<Expr>,
        /// Element type of the array.
        array_type: u32,
    },
    /// A window function call.
    WindowFunc(WindowFuncExpr),
    /// `GROUPING(expr, ...)`.
    Grouping {
        /// Grouping expressions.
        args: Vec<Expr>,
        /// Result type OID (`integer`).
        result_type: u32,
    },
    /// A SQL/JSON query function (`JSON_EXISTS`, `JSON_VALUE`, `JSON_QUERY`).
    JsonFunction {
        /// Which function.
        kind: rusty_funcs::JsonFuncKind,
        /// JSON context expression.
        context: Box<Expr>,
        /// JSON path expression.
        path: Box<Expr>,
        /// `ON EMPTY` behavior, if explicitly written.
        on_empty: Option<JsonBehaviorExpr>,
        /// `ON ERROR` behavior, if explicitly written.
        on_error: Option<JsonBehaviorExpr>,
        /// Result type OID.
        result_type: u32,
    },
    /// The `DEFAULT` keyword in `INSERT`/`UPDATE`.
    Default,
}

/// A resolved `ON EMPTY`/`ON ERROR` behavior of a SQL/JSON function.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonBehaviorExpr {
    /// The behavior kind.
    pub kind: rusty_funcs::JsonBehaviorKind,
    /// The expression of a `DEFAULT` behavior.
    pub expr: Option<Box<Expr>>,
}

impl Expr {
    /// Returns the resolved type OID of this expression.
    #[must_use]
    pub fn expr_type(&self) -> u32 {
        match self {
            Self::Var(var) => var.var_type,
            Self::Const(constant) => constant.const_type,
            Self::Param(param) => param.param_type,
            Self::Op { result_type, .. }
            | Self::Unary { result_type, .. }
            | Self::Func { result_type, .. }
            | Self::JsonRecord { result_type, .. }
            | Self::Case { result_type, .. }
            | Self::Coalesce { result_type, .. }
            | Self::NullIf { result_type, .. }
            | Self::Greatest { result_type, .. }
            | Self::Least { result_type, .. }
            | Self::JsonFunction { result_type, .. }
            | Self::Composite { result_type, .. }
            | Self::FieldAccess { result_type, .. } => *result_type,
            Self::Aggregate(aggregate) => aggregate.result_type,
            Self::WindowFunc(window) => window.result_type,
            Self::Grouping { result_type, .. } => *result_type,
            Self::Cast { target_type, .. } => *target_type,
            Self::Subscript { result_type, .. } => *result_type,
            Self::Array { element_type, .. } => {
                rusty_types::typeio::array_type_oid(*element_type).unwrap_or(*element_type)
            }
            Self::Row(_) => OID_RECORD,
            Self::Bool { .. }
            | Self::Not(_)
            | Self::IsNull { .. }
            | Self::IsBool { .. }
            | Self::IsDistinctFrom { .. }
            | Self::Between { .. }
            | Self::InList { .. }
            | Self::Like { .. } => OID_BOOL,
            Self::ScalarSubquery(query) => query
                .target_list
                .first()
                .map_or(crate::types::OID_UNKNOWN, TargetEntry::type_oid),
            Self::ArraySubquery(query) => {
                let element = query
                    .target_list
                    .first()
                    .map_or(crate::types::OID_UNKNOWN, TargetEntry::type_oid);
                rusty_types::typeio::array_type_oid(element).unwrap_or(element)
            }
            Self::Exists(_)
            | Self::InSubquery { .. }
            | Self::AnyAllSubquery { .. }
            | Self::AnyAllArray { .. } => OID_BOOL,
            Self::Default => crate::types::OID_UNKNOWN,
        }
    }

    /// Returns `true` when the expression contains an aggregate anywhere.
    #[must_use]
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Self::Aggregate(_) => true,
            Self::Op { left, right, .. } => left.contains_aggregate() || right.contains_aggregate(),
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.contains_aggregate(),
            Self::IsDistinctFrom { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Self::Between {
                expr, low, high, ..
            } => expr.contains_aggregate() || low.contains_aggregate() || high.contains_aggregate(),
            Self::InList { expr, list, .. } => {
                expr.contains_aggregate() || list.iter().any(Self::contains_aggregate)
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.contains_aggregate()
                    || lower.as_deref().is_some_and(Self::contains_aggregate)
                    || upper.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.contains_aggregate()
                    || pattern.contains_aggregate()
                    || escape.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. } => args.iter().any(Self::contains_aggregate),
            Self::Func { args, .. } => args.iter().any(Self::contains_aggregate),
            Self::JsonRecord { call, .. } => {
                call.base
                    .as_deref()
                    .is_some_and(Self::contains_aggregate)
                    || call.json.contains_aggregate()
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                operand.as_deref().is_some_and(Self::contains_aggregate)
                    || whens
                        .iter()
                        .any(|(when, then)| when.contains_aggregate() || then.contains_aggregate())
                    || else_result.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::NullIf { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Self::Array { elements, .. } => elements.iter().any(Self::contains_aggregate),
            Self::InSubquery { expr, .. } => expr.contains_aggregate(),
            Self::AnyAllSubquery { left, .. } => left.contains_aggregate(),
            Self::AnyAllArray { left, array, .. } => {
                left.contains_aggregate() || array.contains_aggregate()
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => false,
            Self::WindowFunc(window) => window
                .expressions()
                .iter()
                .any(|expr| expr.contains_aggregate()),
            Self::Grouping { args, .. } => args.iter().any(Self::contains_aggregate),
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.contains_aggregate()
                    || path.contains_aggregate()
                    || on_empty
                        .as_ref()
                        .and_then(|behavior| behavior.expr.as_deref())
                        .is_some_and(Self::contains_aggregate)
                    || on_error
                        .as_ref()
                        .and_then(|behavior| behavior.expr.as_deref())
                        .is_some_and(Self::contains_aggregate)
            }
            Self::Var(_) | Self::Const(_) | Self::Param(_) | Self::Default => false,
        }
    }

    /// Appends every column reference in the expression to `out`.
    ///
    /// References inside aggregate arguments are included; use
    /// [`Expr::collect_non_aggregate_vars`] to skip them.
    pub fn collect_vars(&self, out: &mut Vec<Var>) {
        match self {
            Self::Var(var) => out.push(var.clone()),
            Self::Op { left, right, .. } => {
                left.collect_vars(out);
                right.collect_vars(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_vars(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_vars(out);
                right.collect_vars(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_vars(out);
                low.collect_vars(out);
                high.collect_vars(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_vars(out);
                for item in list {
                    item.collect_vars(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_vars(out);
                if let Some(lower) = lower {
                    lower.collect_vars(out);
                }
                if let Some(upper) = upper {
                    upper.collect_vars(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_vars(out);
                pattern.collect_vars(out);
                if let Some(escape) = escape {
                    escape.collect_vars(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_vars(out);
                }
            }
            Self::Aggregate(aggregate) => {
                for arg in &aggregate.args {
                    arg.collect_vars(out);
                }
                if let Some(filter) = &aggregate.filter {
                    filter.collect_vars(out);
                }
                for key in &aggregate.order_by {
                    key.expr.collect_vars(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_vars(out);
                }
                for (when, then) in whens {
                    when.collect_vars(out);
                    then.collect_vars(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_vars(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_vars(out);
                right.collect_vars(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_vars(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_vars(out),
            Self::AnyAllSubquery { left, .. } => left.collect_vars(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_vars(out);
                array.collect_vars(out);
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => {}
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_vars(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_vars(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_vars(out);
                path.collect_vars(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_vars(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_vars(out);
                }
                call.json.collect_vars(out);
            }
            Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }

    /// Appends the range-table indexes of level-0 column references, without
    /// cloning the variables themselves. Duplicates and ordering are left to
    /// the caller.
    pub fn collect_rte_refs(&self, out: &mut Vec<usize>) {
        match self {
            Self::Var(var) => {
                if var.varlevelsup == 0 {
                    out.push(var.varno);
                }
            }
            Self::Op { left, right, .. } => {
                left.collect_rte_refs(out);
                right.collect_rte_refs(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_rte_refs(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_rte_refs(out);
                right.collect_rte_refs(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_rte_refs(out);
                low.collect_rte_refs(out);
                high.collect_rte_refs(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_rte_refs(out);
                for item in list {
                    item.collect_rte_refs(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_rte_refs(out);
                if let Some(lower) = lower {
                    lower.collect_rte_refs(out);
                }
                if let Some(upper) = upper {
                    upper.collect_rte_refs(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_rte_refs(out);
                pattern.collect_rte_refs(out);
                if let Some(escape) = escape {
                    escape.collect_rte_refs(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_rte_refs(out);
                }
            }
            Self::Aggregate(aggregate) => {
                for arg in &aggregate.args {
                    arg.collect_rte_refs(out);
                }
                if let Some(filter) = &aggregate.filter {
                    filter.collect_rte_refs(out);
                }
                for key in &aggregate.order_by {
                    key.expr.collect_rte_refs(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_rte_refs(out);
                }
                for (when, then) in whens {
                    when.collect_rte_refs(out);
                    then.collect_rte_refs(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_rte_refs(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_rte_refs(out);
                right.collect_rte_refs(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_rte_refs(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_rte_refs(out),
            Self::AnyAllSubquery { left, .. } => left.collect_rte_refs(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_rte_refs(out);
                array.collect_rte_refs(out);
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => {}
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_rte_refs(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_rte_refs(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_rte_refs(out);
                path.collect_rte_refs(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_rte_refs(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_rte_refs(out);
                }
                call.json.collect_rte_refs(out);
            }
            Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }

    /// Appends the `(range-table index, attribute number)` of every column
    /// reference, without cloning the variables or their names. Unlike
    /// [`Expr::collect_rte_refs`], references at every query level are
    /// included, matching [`Expr::collect_vars`].
    pub fn collect_column_keys(&self, out: &mut Vec<(usize, i16)>) {
        match self {
            Self::Var(var) => out.push((var.varno, var.varattno)),
            Self::Op { left, right, .. } => {
                left.collect_column_keys(out);
                right.collect_column_keys(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_column_keys(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_column_keys(out);
                right.collect_column_keys(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_column_keys(out);
                low.collect_column_keys(out);
                high.collect_column_keys(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_column_keys(out);
                for item in list {
                    item.collect_column_keys(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_column_keys(out);
                if let Some(lower) = lower {
                    lower.collect_column_keys(out);
                }
                if let Some(upper) = upper {
                    upper.collect_column_keys(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_column_keys(out);
                pattern.collect_column_keys(out);
                if let Some(escape) = escape {
                    escape.collect_column_keys(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_column_keys(out);
                }
            }
            Self::Aggregate(aggregate) => {
                for arg in &aggregate.args {
                    arg.collect_column_keys(out);
                }
                if let Some(filter) = &aggregate.filter {
                    filter.collect_column_keys(out);
                }
                for key in &aggregate.order_by {
                    key.expr.collect_column_keys(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_column_keys(out);
                }
                for (when, then) in whens {
                    when.collect_column_keys(out);
                    then.collect_column_keys(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_column_keys(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_column_keys(out);
                right.collect_column_keys(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_column_keys(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_column_keys(out),
            Self::AnyAllSubquery { left, .. } => left.collect_column_keys(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_column_keys(out);
                array.collect_column_keys(out);
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => {}
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_column_keys(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_column_keys(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_column_keys(out);
                path.collect_column_keys(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_column_keys(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_column_keys(out);
                }
                call.json.collect_column_keys(out);
            }
            Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }

    /// Appends column references that are not inside an aggregate.
    pub fn collect_non_aggregate_vars(&self, out: &mut Vec<Var>) {
        match self {
            Self::Aggregate(_) => {}
            Self::Op { left, right, .. } => {
                left.collect_non_aggregate_vars(out);
                right.collect_non_aggregate_vars(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_non_aggregate_vars(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_non_aggregate_vars(out);
                right.collect_non_aggregate_vars(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_non_aggregate_vars(out);
                low.collect_non_aggregate_vars(out);
                high.collect_non_aggregate_vars(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_non_aggregate_vars(out);
                for item in list {
                    item.collect_non_aggregate_vars(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_non_aggregate_vars(out);
                if let Some(lower) = lower {
                    lower.collect_non_aggregate_vars(out);
                }
                if let Some(upper) = upper {
                    upper.collect_non_aggregate_vars(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_non_aggregate_vars(out);
                pattern.collect_non_aggregate_vars(out);
                if let Some(escape) = escape {
                    escape.collect_non_aggregate_vars(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_non_aggregate_vars(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_non_aggregate_vars(out);
                }
                for (when, then) in whens {
                    when.collect_non_aggregate_vars(out);
                    then.collect_non_aggregate_vars(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_non_aggregate_vars(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_non_aggregate_vars(out);
                right.collect_non_aggregate_vars(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_non_aggregate_vars(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_non_aggregate_vars(out),
            Self::AnyAllSubquery { left, .. } => left.collect_non_aggregate_vars(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_non_aggregate_vars(out);
                array.collect_non_aggregate_vars(out);
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => {}
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_non_aggregate_vars(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_non_aggregate_vars(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_non_aggregate_vars(out);
                path.collect_non_aggregate_vars(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_non_aggregate_vars(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_non_aggregate_vars(out);
                }
                call.json.collect_non_aggregate_vars(out);
            }
            Self::Var(var) => out.push(var.clone()),
            Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }

    /// Appends every subquery in the expression to `out`, tagged with what the
    /// subplan computes. Nested subqueries inside a collected subquery are not
    /// descended into; they belong to that subquery's plan.
    pub fn collect_subqueries<'a>(&'a self, out: &mut Vec<(&'a SelectQuery, SubPlanKind)>) {
        match self {
            Self::ScalarSubquery(query) => out.push((query, SubPlanKind::Scalar)),
            Self::ArraySubquery(query) => out.push((query, SubPlanKind::Array)),
            Self::Exists(query) => out.push((query, SubPlanKind::Exists)),
            Self::InSubquery { expr, subquery, .. } => {
                expr.collect_subqueries(out);
                out.push((subquery, SubPlanKind::In));
            }
            Self::AnyAllSubquery {
                quantifier,
                left,
                subquery,
                ..
            } => {
                left.collect_subqueries(out);
                out.push((
                    subquery,
                    match quantifier {
                        AnyAllQuantifier::Any => SubPlanKind::Any,
                        AnyAllQuantifier::All => SubPlanKind::All,
                    },
                ));
            }
            Self::AnyAllArray { left, array, .. } => {
                left.collect_subqueries(out);
                array.collect_subqueries(out);
            }
            Self::Op { left, right, .. } => {
                left.collect_subqueries(out);
                right.collect_subqueries(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_subqueries(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_subqueries(out);
                right.collect_subqueries(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_subqueries(out);
                low.collect_subqueries(out);
                high.collect_subqueries(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_subqueries(out);
                for item in list {
                    item.collect_subqueries(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_subqueries(out);
                if let Some(lower) = lower {
                    lower.collect_subqueries(out);
                }
                if let Some(upper) = upper {
                    upper.collect_subqueries(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_subqueries(out);
                pattern.collect_subqueries(out);
                if let Some(escape) = escape {
                    escape.collect_subqueries(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_subqueries(out);
                }
            }
            Self::Aggregate(aggregate) => {
                for arg in &aggregate.args {
                    arg.collect_subqueries(out);
                }
                if let Some(filter) = &aggregate.filter {
                    filter.collect_subqueries(out);
                }
                for key in &aggregate.order_by {
                    key.expr.collect_subqueries(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_subqueries(out);
                }
                for (when, then) in whens {
                    when.collect_subqueries(out);
                    then.collect_subqueries(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_subqueries(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_subqueries(out);
                right.collect_subqueries(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_subqueries(out);
                }
            }
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_subqueries(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_subqueries(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_subqueries(out);
                path.collect_subqueries(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_subqueries(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_subqueries(out);
                }
                call.json.collect_subqueries(out);
            }
            Self::Var(_) | Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }

    /// Returns the local range-table indexes referenced anywhere in the
    /// expression. References to enclosing query levels (`varlevelsup > 0`)
    /// are not part of this query's range table and are excluded.
    #[must_use]
    pub fn referenced_rtes(&self) -> Vec<usize> {
        let mut vars = Vec::new();
        self.collect_vars(&mut vars);
        let mut indexes: Vec<usize> = vars
            .into_iter()
            .filter(|var| var.varlevelsup == 0)
            .map(|var| var.varno)
            .collect();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
    }

    /// Appends every aggregate call in the expression to `out`, without
    /// duplicates.
    pub fn collect_aggregates(&self, out: &mut Vec<Expr>) {
        if let Self::Aggregate(aggregate) = self {
            if !out.contains(self) {
                out.push(self.clone());
            }
            for arg in &aggregate.args {
                arg.collect_aggregates(out);
            }
            if let Some(filter) = &aggregate.filter {
                filter.collect_aggregates(out);
            }
            for key in &aggregate.order_by {
                key.expr.collect_aggregates(out);
            }
            return;
        }
        match self {
            Self::Aggregate(_) => {}
            Self::Op { left, right, .. } => {
                left.collect_aggregates(out);
                right.collect_aggregates(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_aggregates(out),
            Self::IsDistinctFrom { left, right, .. } => {
                left.collect_aggregates(out);
                right.collect_aggregates(out);
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_aggregates(out);
                low.collect_aggregates(out);
                high.collect_aggregates(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_aggregates(out);
                for item in list {
                    item.collect_aggregates(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_aggregates(out);
                if let Some(lower) = lower {
                    lower.collect_aggregates(out);
                }
                if let Some(upper) = upper {
                    upper.collect_aggregates(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_aggregates(out);
                pattern.collect_aggregates(out);
                if let Some(escape) = escape {
                    escape.collect_aggregates(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_aggregates(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_aggregates(out);
                }
                for (when, then) in whens {
                    when.collect_aggregates(out);
                    then.collect_aggregates(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_aggregates(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_aggregates(out);
                right.collect_aggregates(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_aggregates(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_aggregates(out),
            Self::AnyAllSubquery { left, .. } => left.collect_aggregates(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_aggregates(out);
                array.collect_aggregates(out);
            }
            Self::ScalarSubquery(_) | Self::ArraySubquery(_) | Self::Exists(_) => {}
            Self::WindowFunc(window) => {
                for expr in window.expressions() {
                    expr.collect_aggregates(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_aggregates(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_aggregates(out);
                path.collect_aggregates(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_aggregates(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_aggregates(out);
                }
                call.json.collect_aggregates(out);
            }
            Self::Var(_) | Self::Const(_) | Self::Param(_) | Self::Default => {}
        }
    }
    /// Appends every window function call in the expression to `out`, without
    /// duplicates.
    pub fn collect_windows(&self, out: &mut Vec<WindowFuncExpr>) {
        if let Self::WindowFunc(window) = self {
            if !out.contains(window) {
                out.push(window.clone());
            }
            for expr in window.expressions() {
                expr.collect_windows(out);
            }
            return;
        }
        match self {
            Self::Op { left, right, .. } | Self::IsDistinctFrom { left, right, .. } => {
                left.collect_windows(out);
                right.collect_windows(out);
            }
            Self::Unary { expr, .. }
            | Self::Not(expr)
            | Self::IsNull { expr, .. }
            | Self::IsBool { expr, .. }
            | Self::Cast { expr, .. }
            | Self::FieldAccess { expr, .. } => expr.collect_windows(out),
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_windows(out);
                low.collect_windows(out);
                high.collect_windows(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_windows(out);
                for item in list {
                    item.collect_windows(out);
                }
            }
            Self::Subscript {
                expr, lower, upper, ..
            } => {
                expr.collect_windows(out);
                if let Some(lower) = lower {
                    lower.collect_windows(out);
                }
                if let Some(upper) = upper {
                    upper.collect_windows(out);
                }
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                expr.collect_windows(out);
                pattern.collect_windows(out);
                if let Some(escape) = escape {
                    escape.collect_windows(out);
                }
            }
            Self::Bool { args, .. }
            | Self::Row(args)
            | Self::Composite { fields: args, .. }
            | Self::Greatest { args, .. }
            | Self::Least { args, .. }
            | Self::Coalesce { args, .. }
            | Self::Func { args, .. } => {
                for arg in args {
                    arg.collect_windows(out);
                }
            }
            Self::Case {
                operand,
                whens,
                else_result,
                ..
            } => {
                if let Some(operand) = operand {
                    operand.collect_windows(out);
                }
                for (when, then) in whens {
                    when.collect_windows(out);
                    then.collect_windows(out);
                }
                if let Some(else_result) = else_result {
                    else_result.collect_windows(out);
                }
            }
            Self::NullIf { left, right, .. } => {
                left.collect_windows(out);
                right.collect_windows(out);
            }
            Self::Array { elements, .. } => {
                for element in elements {
                    element.collect_windows(out);
                }
            }
            Self::InSubquery { expr, .. } => expr.collect_windows(out),
            Self::AnyAllSubquery { left, .. } => left.collect_windows(out),
            Self::AnyAllArray { left, array, .. } => {
                left.collect_windows(out);
                array.collect_windows(out);
            }
            Self::Aggregate(aggregate) => {
                for arg in &aggregate.args {
                    arg.collect_windows(out);
                }
                if let Some(filter) = &aggregate.filter {
                    filter.collect_windows(out);
                }
                for key in &aggregate.order_by {
                    key.expr.collect_windows(out);
                }
            }
            Self::Grouping { args, .. } => {
                for arg in args {
                    arg.collect_windows(out);
                }
            }
            Self::JsonFunction {
                context,
                path,
                on_empty,
                on_error,
                ..
            } => {
                context.collect_windows(out);
                path.collect_windows(out);
                for behavior in [on_empty, on_error].into_iter().flatten() {
                    if let Some(expr) = &behavior.expr {
                        expr.collect_windows(out);
                    }
                }
            }
            Self::JsonRecord { call, .. } => {
                if let Some(base) = &call.base {
                    base.collect_windows(out);
                }
                call.json.collect_windows(out);
            }
            Self::WindowFunc(_)
            | Self::ScalarSubquery(_)
            | Self::ArraySubquery(_)
            | Self::Exists(_)
            | Self::Var(_)
            | Self::Const(_)
            | Self::Param(_)
            | Self::Default => {}
        }
    }
}

/// A column of a query's output target list.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetEntry {
    /// 1-based output column number.
    pub resno: usize,
    /// Output column name.
    pub name: String,
    /// The expression producing it.
    pub expr: Expr,
}

impl TargetEntry {
    /// Returns the output type OID.
    #[must_use]
    pub fn type_oid(&self) -> u32 {
        self.expr.expr_type()
    }
}

/// A resolved window function call.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFuncExpr {
    /// Function name (`row_number`, `rank`, `sum`, ...).
    pub name: String,
    /// Argument expressions.
    pub args: Vec<Expr>,
    /// Whether `DISTINCT` was written (window aggregates).
    pub distinct: bool,
    /// Whether the argument was `*` (`count(*) OVER ...`).
    pub star: bool,
    /// Optional `FILTER (WHERE ...)`.
    pub filter: Option<Box<Expr>>,
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` keys inside the window.
    pub order_by: Vec<SortGroupClause>,
    /// Frame clause, with defaults applied.
    pub frame: WindowFrame,
    /// Result type OID.
    pub result_type: u32,
}

impl WindowFuncExpr {
    /// Appends every expression owned by the window function (arguments,
    /// filter, partition keys, order keys and frame bounds) to `out`.
    pub fn expressions(&self) -> Vec<&Expr> {
        let mut out: Vec<&Expr> = Vec::new();
        out.extend(&self.args);
        if let Some(filter) = &self.filter {
            out.push(filter);
        }
        out.extend(&self.partition_by);
        for clause in &self.order_by {
            out.push(&clause.expr);
        }
        out.extend(self.frame.start.expression());
        out.extend(self.frame.end.expression());
        out
    }
}

/// A window frame clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// `ROWS`, `RANGE` or `GROUPS`.
    pub mode: WindowFrameMode,
    /// Frame start bound.
    pub start: WindowFrameBound,
    /// Frame end bound.
    pub end: WindowFrameBound,
    /// `EXCLUDE` clause.
    pub exclusion: WindowFrameExclusion,
}

impl WindowFrame {
    /// The default frame: `RANGE UNBOUNDED PRECEDING TO CURRENT ROW` when the
    /// window is ordered, and the whole partition otherwise.
    #[must_use]
    pub fn default_for(has_order_by: bool) -> Self {
        Self {
            mode: WindowFrameMode::Range,
            start: WindowFrameBound::UnboundedPreceding,
            end: if has_order_by {
                WindowFrameBound::CurrentRow
            } else {
                WindowFrameBound::UnboundedFollowing
            },
            exclusion: WindowFrameExclusion::NoOthers,
        }
    }
}

/// The mode of a window frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameMode {
    /// `ROWS`
    Rows,
    /// `RANGE`
    Range,
    /// `GROUPS`
    Groups,
}

impl WindowFrameMode {
    /// Returns the SQL keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rows => "ROWS",
            Self::Range => "RANGE",
            Self::Groups => "GROUPS",
        }
    }
}

/// One bound of a window frame.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowFrameBound {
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

impl WindowFrameBound {
    /// The bound's offset expression, if any.
    #[must_use]
    pub fn expression(&self) -> Option<&Expr> {
        match self {
            Self::Preceding(expr) | Self::Following(expr) => Some(expr.as_ref()),
            Self::UnboundedPreceding | Self::CurrentRow | Self::UnboundedFollowing => None,
        }
    }
}

/// A window frame's `EXCLUDE` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameExclusion {
    /// `EXCLUDE NO OTHERS` (the default).
    NoOthers,
    /// `EXCLUDE CURRENT ROW`
    CurrentRow,
    /// `EXCLUDE GROUP`
    Group,
    /// `EXCLUDE TIES`
    Ties,
}

impl WindowFrameExclusion {
    /// Returns the SQL keywords.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoOthers => "NO OTHERS",
            Self::CurrentRow => "CURRENT ROW",
            Self::Group => "GROUP",
            Self::Ties => "TIES",
        }
    }
}

/// A compiled description of a window frame that an executor can evaluate
/// without re-deriving SQL semantics.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDescriptor {
    /// Frame mode (`ROWS`, `RANGE`, `GROUPS`).
    pub mode: WindowFrameMode,
    /// Start bound operator.
    pub start: FrameBoundDescriptor,
    /// End bound operator.
    pub end: FrameBoundDescriptor,
    /// Exclusion operator.
    pub exclusion: WindowFrameExclusion,
    /// How peer rows are detected.
    pub peers: PeerDetection,
}

impl FrameDescriptor {
    /// Compiles a resolved [`WindowFrame`].
    ///
    /// `has_order_by` selects peer detection: an ordered `RANGE` frame uses
    /// value peers, an ordered `GROUPS` frame uses group peers, and everything
    /// else compares physical row positions.
    #[must_use]
    pub fn compile(frame: &WindowFrame, has_order_by: bool) -> Self {
        let peers = if !has_order_by {
            PeerDetection::None
        } else {
            match frame.mode {
                WindowFrameMode::Range => PeerDetection::RangePeers,
                WindowFrameMode::Groups => PeerDetection::GroupsPeers,
                WindowFrameMode::Rows => PeerDetection::None,
            }
        };
        Self {
            mode: frame.mode,
            start: FrameBoundDescriptor::compile(&frame.start),
            end: FrameBoundDescriptor::compile(&frame.end),
            exclusion: frame.exclusion,
            peers,
        }
    }
}

/// One compiled frame bound.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameBoundDescriptor {
    /// Which bound operator.
    pub kind: FrameBoundKind,
    /// The offset expression for `n PRECEDING`/`n FOLLOWING`.
    pub offset: Option<Expr>,
}

impl FrameBoundDescriptor {
    /// Compiles a resolved bound.
    #[must_use]
    pub fn compile(bound: &WindowFrameBound) -> Self {
        match bound {
            WindowFrameBound::UnboundedPreceding => Self {
                kind: FrameBoundKind::UnboundedPreceding,
                offset: None,
            },
            WindowFrameBound::Preceding(expr) => Self {
                kind: FrameBoundKind::Preceding,
                offset: Some((**expr).clone()),
            },
            WindowFrameBound::CurrentRow => Self {
                kind: FrameBoundKind::CurrentRow,
                offset: None,
            },
            WindowFrameBound::Following(expr) => Self {
                kind: FrameBoundKind::Following,
                offset: Some((**expr).clone()),
            },
            WindowFrameBound::UnboundedFollowing => Self {
                kind: FrameBoundKind::UnboundedFollowing,
                offset: None,
            },
        }
    }
}

/// The operator of a compiled frame bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBoundKind {
    /// `UNBOUNDED PRECEDING`
    UnboundedPreceding,
    /// `n PRECEDING`
    Preceding,
    /// `CURRENT ROW`
    CurrentRow,
    /// `n FOLLOWING`
    Following,
    /// `UNBOUNDED FOLLOWING`
    UnboundedFollowing,
}

impl FrameBoundKind {
    /// Returns the executor-facing operator name.
    #[must_use]
    pub const fn operator(self) -> &'static str {
        match self {
            Self::UnboundedPreceding => "unbounded_preceding",
            Self::Preceding => "preceding",
            Self::CurrentRow => "current_row",
            Self::Following => "following",
            Self::UnboundedFollowing => "unbounded_following",
        }
    }
}

/// How a frame finds peer rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerDetection {
    /// Compare physical row positions (`ROWS`, or no ordering).
    None,
    /// Compare `ORDER BY` values (`RANGE`).
    RangePeers,
    /// Compare peer groups (`GROUPS`).
    GroupsPeers,
}

impl PeerDetection {
    /// Returns the executor-facing mode name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RangePeers => "range_peers",
            Self::GroupsPeers => "groups_peers",
        }
    }
}

/// One `ORDER BY`/`GROUP BY` resolved item.
#[derive(Debug, Clone, PartialEq)]
pub struct SortGroupClause {
    /// The sort/group expression.
    pub expr: Expr,
    /// `true` for `ASC` (the default), `false` for `DESC`.
    pub ascending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub nulls_first: bool,
}

/// The kind of a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    /// `[INNER] JOIN`
    Inner,
    /// `LEFT [OUTER] JOIN`
    Left,
    /// `RIGHT [OUTER] JOIN`
    Right,
    /// `FULL [OUTER] JOIN`
    Full,
    /// `CROSS JOIN` or a comma-separated `FROM` list.
    Cross,
    /// Semi join used for `IN`/`EXISTS`.
    Semi,
    /// Anti join used for `NOT IN`/`NOT EXISTS`.
    Anti,
}

impl JoinType {
    /// Returns the SQL keyword(s) for the join.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inner => "INNER JOIN",
            Self::Left => "LEFT JOIN",
            Self::Right => "RIGHT JOIN",
            Self::Full => "FULL JOIN",
            Self::Cross => "CROSS JOIN",
            Self::Semi => "SEMI JOIN",
            Self::Anti => "ANTI JOIN",
        }
    }

    /// Returns `true` for the outer joins.
    #[must_use]
    pub const fn is_outer(self) -> bool {
        matches!(self, Self::Left | Self::Right | Self::Full)
    }
}

/// A resolved join node.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinNode {
    /// The join type.
    pub join_type: JoinType,
    /// Left input.
    pub left: JoinTree,
    /// Right input.
    pub right: JoinTree,
    /// Conditions from `ON` (conjuncts).
    pub quals: Vec<Expr>,
    /// Column names from `USING`.
    pub using_columns: Vec<String>,
}

/// A tree of range-table references and joins.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinTree {
    /// No `FROM` clause at all.
    Empty,
    /// A single range-table entry.
    RangeTblRef(usize),
    /// A join of two inputs.
    Join(Box<JoinNode>),
}

impl JoinTree {
    /// Appends every range-table index in the tree, in left-to-right order.
    pub fn collect_rtes(&self, out: &mut Vec<usize>) {
        match self {
            Self::Empty => {}
            Self::RangeTblRef(index) => out.push(*index),
            Self::Join(join) => {
                join.left.collect_rtes(out);
                join.right.collect_rtes(out);
            }
        }
    }

    /// Returns the range-table indexes in the tree.
    #[must_use]
    pub fn rtes(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_rtes(&mut out);
        out
    }
}

/// A resolved `SELECT`.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectQuery {
    /// Range table.
    pub rtable: Vec<RangeTblEntry>,
    /// `FROM`/`JOIN` structure.
    pub jointree: JoinTree,
    /// Output target list.
    pub target_list: Vec<TargetEntry>,
    /// `WHERE` predicate (conjuncts not flattened here).
    pub where_clause: Option<Expr>,
    /// Resolved `GROUP BY` items (the union of all grouping-set expressions).
    pub group_by: Vec<Expr>,
    /// Expanded grouping sets when `GROUPING SETS`/`ROLLUP`/`CUBE` was used.
    /// Empty for a plain `GROUP BY`; one entry per set, each listing the
    /// grouping expressions present in that set.
    pub grouping_sets: Vec<Vec<Expr>>,
    /// `HAVING` predicate.
    pub having: Option<Expr>,
    /// Resolved `ORDER BY` items.
    pub sort_clause: Vec<SortGroupClause>,
    /// `LIMIT` as a constant, if present.
    pub limit: Option<i64>,
    /// `OFFSET` as a constant, if present.
    pub offset: Option<i64>,
    /// Whether plain `DISTINCT` was written.
    pub distinct: bool,
    /// Expressions of `DISTINCT ON (...)`.
    pub distinct_on: Vec<Expr>,
    /// Set operation producing this query's rows, when it is a set operation.
    pub set_op: Option<Box<SetOperation>>,
    /// Row expressions when this query is a `VALUES (...)` list.
    pub values: Option<Vec<Vec<Expr>>>,
    /// Common table expressions visible to this query.
    pub ctes: Vec<CteQuery>,
}

/// A resolved set operation.
#[derive(Debug, Clone, PartialEq)]
pub struct SetOperation {
    /// Which operation.
    pub op: SetOperationKind,
    /// Whether `ALL` was written (duplicates kept).
    pub all: bool,
    /// Left input.
    pub left: Box<SelectQuery>,
    /// Right input.
    pub right: Box<SelectQuery>,
    /// Output target list (names and common types from the left input).
    pub target_list: Vec<TargetEntry>,
}

/// The kind of a set operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperationKind {
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

impl SetOperationKind {
    /// Returns the SQL keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Union => "UNION",
            Self::Intersect => "INTERSECT",
            Self::Except => "EXCEPT",
        }
    }
}

/// What a subplan computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubPlanKind {
    /// A scalar subquery.
    Scalar,
    /// An `ARRAY(SELECT ...)` subquery.
    Array,
    /// `EXISTS (...)`.
    Exists,
    /// `x IN (SELECT ...)`.
    In,
    /// `x = ANY (SELECT ...)`.
    Any,
    /// `x = ALL (SELECT ...)`.
    All,
}

/// Where an `INSERT` gets its rows.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (...), ...` or `DEFAULT VALUES`.
    Values(Vec<Vec<Expr>>),
    /// An `INSERT ... SELECT`.
    Select(Box<SelectQuery>),
}

/// The conflict target of an `ON CONFLICT` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictTarget {
    /// `ON CONFLICT (column, ...)`.
    Columns(Vec<ResolvedColumn>),
    /// `ON CONFLICT ON CONSTRAINT name`.
    Constraint(String),
}

/// What an `ON CONFLICT` clause does.
#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictAction {
    /// `DO NOTHING`.
    DoNothing,
    /// `DO UPDATE SET ... [WHERE ...]`.
    DoUpdate {
        /// Assignments to the conflicting row.
        assignments: Vec<Assignment>,
        /// Optional `WHERE` predicate.
        where_clause: Option<Expr>,
    },
}

/// A resolved `ON CONFLICT` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflictPlan {
    /// Conflict target columns or constraint, if one was written (or inferred).
    pub target: Option<OnConflictTarget>,
    /// Action taken when a conflict is found.
    pub action: OnConflictAction,
}

/// A resolved `INSERT`.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertQuery {
    /// The target relation as a range-table entry (index 1).
    pub relation: RangeTblEntry,
    /// Target columns, in the order values are supplied.
    pub columns: Vec<ResolvedColumn>,
    /// Row source.
    pub source: InsertSource,
    /// Optional `ON CONFLICT` clause.
    pub on_conflict: Option<OnConflictPlan>,
    /// `RETURNING` target list.
    pub returning: Vec<TargetEntry>,
    /// Common table expressions defined by the statement's `WITH` clause.
    pub ctes: Vec<CteQuery>,
}

/// One `SET column = value` assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// The target column.
    pub column: ResolvedColumn,
    /// The new value (may be [`Expr::Default`]).
    pub value: Expr,
}

/// A resolved `UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateQuery {
    /// The target relation (range-table index 1).
    pub relation: RangeTblEntry,
    /// Target plus `FROM` range table.
    pub rtable: Vec<RangeTblEntry>,
    /// Join structure of the target and `FROM` items.
    pub jointree: JoinTree,
    /// `SET` assignments.
    pub assignments: Vec<Assignment>,
    /// `WHERE` predicate.
    pub where_clause: Option<Expr>,
    /// `RETURNING` target list.
    pub returning: Vec<TargetEntry>,
    /// Common table expressions defined by the statement's `WITH` clause.
    pub ctes: Vec<CteQuery>,
}

/// A resolved `DELETE`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeleteQuery {
    /// The target relation (range-table index 1).
    pub relation: RangeTblEntry,
    /// Target plus `USING` range table.
    pub rtable: Vec<RangeTblEntry>,
    /// Join structure of the target and `USING` items.
    pub jointree: JoinTree,
    /// `WHERE` predicate.
    pub where_clause: Option<Expr>,
    /// `RETURNING` target list.
    pub returning: Vec<TargetEntry>,
    /// Common table expressions defined by the statement's `WITH` clause.
    pub ctes: Vec<CteQuery>,
}

/// The quantifier of an `ANY`/`ALL` comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyAllQuantifier {
    /// `ANY` (or `SOME`)
    Any,
    /// `ALL`
    All,
}

impl AnyAllQuantifier {
    /// Returns the SQL keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "ANY",
            Self::All => "ALL",
        }
    }
}

/// A resolved `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTableQuery {
    /// Relation name.
    pub relation_name: String,
    /// Target namespace OID.
    pub namespace: Oid,
    /// Target namespace name.
    pub namespace_name: String,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the table is temporary.
    pub temporary: bool,
    /// Column definitions.
    pub columns: Vec<CreateColumn>,
    /// Access method from `USING`, defaulting to `heap`.
    pub access_method: String,
    /// Storage parameters that were accepted and ignored.
    pub ignored_storage_parameters: Vec<String>,
    /// Tablespace that was accepted and ignored.
    pub ignored_tablespace: Option<String>,
}

/// One column of a resolved `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateColumn {
    /// Column name.
    pub name: String,
    /// Column type OID.
    pub type_oid: u32,
    /// Whether the column is `NOT NULL`.
    pub not_null: bool,
}

/// A resolved `MERGE`.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeQuery {
    /// The target relation (range-table index 1).
    pub target: RangeTblEntry,
    /// Target plus source range table.
    pub rtable: Vec<RangeTblEntry>,
    /// Left join of target and source with the `ON` condition.
    pub jointree: JoinTree,
    /// The analyzed `ON` condition.
    pub on: Expr,
    /// The `WHEN` clauses, in source order.
    pub whens: Vec<MergeWhenPlan>,
    /// `RETURNING` target list.
    pub returning: Vec<TargetEntry>,
    /// Common table expressions defined by the statement's `WITH` clause.
    pub ctes: Vec<CteQuery>,
}

/// One resolved `WHEN ... THEN ...` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeWhenPlan {
    /// `true` for `WHEN MATCHED`.
    pub matched: bool,
    /// Optional `AND` condition.
    pub condition: Option<Expr>,
    /// The action to take.
    pub action: MergeActionPlan,
}

/// A resolved `MERGE` action.
#[derive(Debug, Clone, PartialEq)]
pub enum MergeActionPlan {
    /// `UPDATE SET ...`
    Update(Vec<Assignment>),
    /// `DELETE`
    Delete,
    /// `DO NOTHING`
    DoNothing,
    /// `INSERT (...) VALUES (...)`
    Insert {
        /// Target columns.
        columns: Vec<ResolvedColumn>,
        /// Values, one per column.
        values: Vec<Expr>,
    },
}

/// A resolved `CREATE SCHEMA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSchemaQuery {
    /// Schema name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Optional `AUTHORIZATION` role.
    pub authorization: Option<String>,
}

/// A resolved `CREATE VIEW`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewQuery {
    /// View name.
    pub name: String,
    /// Target namespace OID.
    pub namespace: Oid,
    /// Target namespace name.
    pub namespace_name: String,
    /// Whether `OR REPLACE` was written.
    pub or_replace: bool,
    /// Whether the view is temporary.
    pub temporary: bool,
    /// Optional column aliases.
    pub columns: Vec<String>,
    /// The analyzed view query.
    pub query: Box<SelectQuery>,
}

/// One column/expression in a resolved `CREATE INDEX`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexColumn {
    /// The indexed expression.
    pub expr: Expr,
    /// Display name for the column/expression.
    pub name: String,
    /// Sort order.
    pub descending: bool,
    /// Null ordering.
    pub nulls_first: bool,
}

/// A resolved `CREATE INDEX`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexQuery {
    /// Index name.
    pub name: String,
    /// Target relation.
    pub relation: RangeTblEntry,
    /// Whether the index is unique.
    pub unique: bool,
    /// Whether `CONCURRENTLY` was written.
    pub concurrent: bool,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Access method name (default `btree`).
    pub access_method: String,
    /// Indexed columns/expressions.
    pub columns: Vec<CreateIndexColumn>,
    /// Optional partial-index predicate.
    pub predicate: Option<Expr>,
}

/// A resolved `CREATE SEQUENCE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSequenceQuery {
    /// Sequence name.
    pub name: String,
    /// Target namespace OID.
    pub namespace: Oid,
    /// Target namespace name.
    pub namespace_name: String,
    /// Whether `IF NOT EXISTS` was written.
    pub if_not_exists: bool,
    /// Whether the sequence is temporary.
    pub temporary: bool,
}

/// A resolved `CREATE TYPE ... AS ENUM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTypeQuery {
    /// Type name.
    pub name: String,
    /// Target namespace OID.
    pub namespace: Oid,
    /// Target namespace name.
    pub namespace_name: String,
    /// Enum labels in source order.
    pub labels: Vec<String>,
}

/// A resolved `CREATE DOMAIN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDomainQuery {
    /// Domain name.
    pub name: String,
    /// Target namespace OID.
    pub namespace: Oid,
    /// Target namespace name.
    pub namespace_name: String,
    /// Base type OID.
    pub base_type_oid: u32,
}

/// Kind of object targeted by a supported `DROP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropObjectKind {
    /// `DROP TABLE`
    Table,
    /// `DROP VIEW`
    View,
    /// `DROP INDEX`
    Index,
    /// `DROP SCHEMA`
    Schema,
    /// `DROP SEQUENCE`
    Sequence,
    /// `DROP TYPE`
    Type,
    /// `DROP DOMAIN`
    Domain,
}

impl DropObjectKind {
    /// Returns the SQL keyword for the object kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::Index => "INDEX",
            Self::Schema => "SCHEMA",
            Self::Sequence => "SEQUENCE",
            Self::Type => "TYPE",
            Self::Domain => "DOMAIN",
        }
    }
}

/// One resolved target of a `DROP`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTarget {
    /// Display name.
    pub name: String,
    /// Schema name when resolved/qualified.
    pub namespace_name: Option<String>,
    /// Resolved OID when the object exists.
    pub oid: Option<Oid>,
}

/// A resolved `DROP`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropObjectQuery {
    /// Object kind.
    pub kind: DropObjectKind,
    /// Whether `IF EXISTS` was written.
    pub if_exists: bool,
    /// Targets.
    pub names: Vec<DropTarget>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
}

/// A resolved `TRUNCATE` target.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncateTarget {
    /// The target relation.
    pub relation: RangeTblEntry,
}

/// A resolved `TRUNCATE`.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncateQuery {
    /// Target relations.
    pub targets: Vec<TruncateTarget>,
    /// Whether `CASCADE` was written.
    pub cascade: bool,
    /// `RESTART IDENTITY` / `CONTINUE IDENTITY` choice.
    pub restart_identity: Option<bool>,
}

/// A fully analyzed statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Query {
    /// A `SELECT`.
    Select(SelectQuery),
    /// An `INSERT`.
    Insert(InsertQuery),
    /// An `UPDATE`.
    Update(UpdateQuery),
    /// A `DELETE`.
    Delete(DeleteQuery),
    /// A `MERGE`.
    Merge(MergeQuery),
    /// A `CREATE TABLE`.
    CreateTable(CreateTableQuery),
    /// A `CREATE SCHEMA`.
    CreateSchema(CreateSchemaQuery),
    /// A `CREATE VIEW`.
    CreateView(CreateViewQuery),
    /// A `CREATE INDEX`.
    CreateIndex(CreateIndexQuery),
    /// A `CREATE SEQUENCE`.
    CreateSequence(CreateSequenceQuery),
    /// A `CREATE TYPE`.
    CreateType(CreateTypeQuery),
    /// A `CREATE DOMAIN`.
    CreateDomain(CreateDomainQuery),
    /// A `DROP`.
    DropObject(DropObjectQuery),
    /// A `TRUNCATE`.
    Truncate(TruncateQuery),
}

impl Query {
    /// Returns the command tag.
    #[must_use]
    pub const fn command_name(&self) -> &'static str {
        match self {
            Self::Select(_) => "SELECT",
            Self::Insert(_) => "INSERT",
            Self::Update(_) => "UPDATE",
            Self::Delete(_) => "DELETE",
            Self::Merge(_) => "MERGE",
            Self::CreateTable(_) => "CREATE TABLE",
            Self::CreateSchema(_) => "CREATE SCHEMA",
            Self::CreateView(_) => "CREATE VIEW",
            Self::CreateIndex(_) => "CREATE INDEX",
            Self::CreateSequence(_) => "CREATE SEQUENCE",
            Self::CreateType(_) => "CREATE TYPE",
            Self::CreateDomain(_) => "CREATE DOMAIN",
            Self::DropObject(_) => "DROP",
            Self::Truncate(_) => "TRUNCATE",
        }
    }

    /// Returns the range table of the query.
    #[must_use]
    pub fn rtable(&self) -> &[RangeTblEntry] {
        match self {
            Self::Select(query) => &query.rtable,
            Self::Insert(query) => std::slice::from_ref(&query.relation),
            Self::Update(query) => &query.rtable,
            Self::Delete(query) => &query.rtable,
            Self::Merge(query) => &query.rtable,
            Self::CreateTable(_)
            | Self::CreateSchema(_)
            | Self::CreateView(_)
            | Self::CreateIndex(_)
            | Self::CreateSequence(_)
            | Self::CreateType(_)
            | Self::CreateDomain(_)
            | Self::DropObject(_)
            | Self::Truncate(_) => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AggregateExpr, Const, ConstValue, Expr, Var};
    use rusty_types::oid::{OID_BOOL, OID_INT4};

    fn var() -> Expr {
        Expr::Var(Var {
            varno: 1,
            varattno: 1,
            relation: "t".to_owned(),
            name: "id".to_owned(),
            var_type: OID_INT4,
            varlevelsup: 0,
        })
    }

    #[test]
    fn expression_types_and_aggregate_detection() {
        assert_eq!(var().expr_type(), OID_INT4);
        assert!(!var().contains_aggregate());
        let aggregate = Expr::Aggregate(AggregateExpr {
            name: "count".to_owned(),
            args: vec![var()],
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            within_group: Vec::new(),
            result_type: OID_INT4,
        });
        assert!(aggregate.contains_aggregate());
        let comparison = Expr::Op {
            op: super::OpKind::Gt,
            left: Box::new(aggregate),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::Number("0".to_owned()),
                const_type: OID_INT4,
            })),
            result_type: OID_BOOL,
        };
        assert!(comparison.contains_aggregate());
        assert_eq!(comparison.expr_type(), OID_BOOL);
    }

    #[test]
    fn collects_vars_including_aggregates() {
        let expr = Expr::Bool {
            op: super::BoolOp::And,
            args: vec![
                var(),
                Expr::IsNull {
                    expr: Box::new(var()),
                    negated: false,
                },
            ],
        };
        let mut vars = Vec::new();
        expr.collect_vars(&mut vars);
        assert_eq!(vars.len(), 2);
        let mut non_aggregate = Vec::new();
        expr.collect_non_aggregate_vars(&mut non_aggregate);
        assert_eq!(non_aggregate.len(), 2);
    }
}
