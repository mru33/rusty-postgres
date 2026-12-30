//! Expression compilation and evaluation.
//!
//! [`Layout`] describes how a node's input columns can be addressed: which
//! range-table/attribute pair each column came from, and which expression each
//! column computes. [`ExprCompiler`] turns a [`rusty_planner::query::Expr`] into
//! a [`CompiledExpr`] that evaluates over whole [`Batch`]es. Scalar operators
//! and casts resolve through the [`rusty_funcs`] registry, which also provides
//! strict-NULL handling and three-valued boolean logic.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::hash::Hash;
use std::rc::Rc;

use rusty_funcs::{
    AggregateKind, FunctionKind, Implementation, JsonBehaviorKind, JsonFuncKind, JsonRecordKind,
    RecordField, Registry, ResolvedJsonOutcome, ScalarFn, cast, eval_json_function,
    eval_json_record, resolve_json_outcome,
};
use rusty_planner::plan::{GroupingPlan, PlanColumn, WindowAggPlan};
use rusty_planner::query::{
    AggregateExpr, AnyAllQuantifier, BoolOp, Const, ConstValue, Expr, JsonBehaviorExpr, OpKind,
    SubPlanKind, UnaryKind, Var, WindowFuncExpr,
};
use rusty_planner::types::OID_RECORD;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL,
    OID_INVALID, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
};

use crate::error::ExecError;
use crate::exec::UserFunctionProvider;
use crate::subquery::SubqueryScope;
use crate::vector::{Batch, Vector};

/// `unknown` pseudo-type OID.
const OID_UNKNOWN: u32 = 705;

/// One addressable input column.
#[derive(Clone, Debug)]
struct Slot {
    /// Column name, used as a last-resort match.
    name: String,
    /// Column type OID.
    type_oid: u32,
    /// Range-table index and attribute number this column came from.
    var: Option<(usize, i16)>,
    /// The expression this column computes, used to match projections,
    /// grouping keys and aggregate outputs.
    key: Option<Expr>,
}

/// The grouping-mask column produced by a `Grouping` node.
#[derive(Clone, Debug)]
struct GroupingInfo {
    column: usize,
    group_by: Vec<Expr>,
}

/// The set of columns an expression can reference, in batch order.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layout {
    slots: Vec<Slot>,
    grouping: Option<GroupingInfo>,
}

impl Layout {
    /// An empty layout (no columns), as used by `Result` and `Values`.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns the type OID of column `index`.
    pub fn type_oid(&self, index: usize) -> Option<u32> {
        self.slots.get(index).map(|slot| slot.type_oid)
    }

    /// Builds the layout of a sequential scan: columns in attribute order.
    pub fn from_scan(rte_index: usize, schema: &[PlanColumn]) -> Self {
        let slots = schema
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let attnum = i16::try_from(index + 1).unwrap_or(i16::MAX);
                Slot {
                    name: column.name.clone(),
                    type_oid: column.type_oid,
                    var: Some((rte_index, attnum)),
                    key: Some(var_expr(rte_index, attnum, &column.name, column.type_oid)),
                }
            })
            .collect();
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds the layout of a window aggregate's output.
    ///
    /// The input columns keep their addresses and keys. Each window function
    /// appends a column keyed by the [`Expr::WindowFunc`] call it computes, so
    /// expressions in the surrounding query can resolve to that output column.
    pub fn from_window_agg(input: &Self, node: &WindowAggPlan) -> Self {
        let mut slots = input.slots.clone();
        let input_width = input.slots.len();
        for (index, function) in node.functions.iter().enumerate() {
            let column = node.schema.get(input_width + index);
            let name = column.map_or_else(|| function.name.clone(), |column| column.name.clone());
            let type_oid = column.map_or(function.result_type, |column| column.type_oid);
            let expr = Expr::WindowFunc(WindowFuncExpr {
                name: function.name.clone(),
                args: function.args.clone(),
                distinct: false,
                star: function.star,
                filter: function.filter.clone(),
                partition_by: node.partition_by.clone(),
                order_by: node.order_by.clone(),
                frame: function.frame.clone(),
                result_type: function.result_type,
            });
            let attnum = i16::try_from(input_width + index + 1).unwrap_or(i16::MAX);
            slots.push(Slot {
                name,
                type_oid,
                var: Some((1, attnum)),
                key: Some(expr),
            });
        }
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds a layout of named columns with no range-table origin.
    pub fn from_columns(schema: &[PlanColumn]) -> Self {
        let slots = schema
            .iter()
            .map(|column| Slot {
                name: column.name.clone(),
                type_oid: column.type_oid,
                var: None,
                key: None,
            })
            .collect();
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds the layout of a relation's full row, as returned by a DML sink:
    /// attribute `i + 1` is column `i` of range-table entry 1.
    pub fn from_relation(schema: &[PlanColumn]) -> Self {
        Self::from_scan(1, schema)
    }

    /// Concatenates two layouts.
    pub fn concat(left: &Self, right: &Self) -> Self {
        let mut slots = left.slots.clone();
        slots.extend(right.slots.clone());
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds the layout of a projection's output.
    pub fn from_project(
        schema: &[PlanColumn],
        targets: &[rusty_planner::query::TargetEntry],
    ) -> Self {
        let slots = targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                let var = match &target.expr {
                    Expr::Var(var) => Some((var.varno, var.varattno)),
                    _ => None,
                };
                Slot {
                    name: schema
                        .get(index)
                        .map_or_else(|| target.name.clone(), |column| column.name.clone()),
                    type_oid: target.type_oid(),
                    var,
                    key: Some(target.expr.clone()),
                }
            })
            .collect();
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds the layout of an aggregate's output: grouping columns followed
    /// by aggregate columns.
    pub fn from_aggregate(schema: &[PlanColumn], group_by: &[Expr], aggregates: &[Expr]) -> Self {
        let mut entries: Vec<(Expr, Option<(usize, i16)>)> = Vec::new();
        for group in group_by {
            let var = match group {
                Expr::Var(var) => Some((var.varno, var.varattno)),
                _ => None,
            };
            entries.push((group.clone(), var));
        }
        for aggregate in aggregates {
            entries.push((aggregate.clone(), None));
        }
        let slots = entries
            .into_iter()
            .enumerate()
            .map(|(index, (expr, var))| Slot {
                name: schema
                    .get(index)
                    .map_or_else(String::new, |column| column.name.clone()),
                type_oid: schema
                    .get(index)
                    .map_or_else(|| expr.expr_type(), |column| column.type_oid),
                var,
                key: Some(expr),
            })
            .collect();
        Self {
            slots,
            grouping: None,
        }
    }

    /// Builds the layout of a `Grouping` node's output: the full grouping
    /// expressions, the aggregate outputs and the grouping bitmask column.
    pub fn from_grouping(node: &GroupingPlan) -> Self {
        let mut slots = Vec::with_capacity(node.schema.len());
        for (index, group) in node.group_by.iter().enumerate() {
            let var = match group {
                Expr::Var(var) => Some((var.varno, var.varattno)),
                _ => None,
            };
            slots.push(Slot {
                name: node
                    .schema
                    .get(index)
                    .map_or_else(String::new, |column| column.name.clone()),
                type_oid: node
                    .schema
                    .get(index)
                    .map_or_else(|| group.expr_type(), |column| column.type_oid),
                var,
                key: Some(group.clone()),
            });
        }
        let mut next = node.group_by.len();
        for aggregate in &node.aggregates {
            slots.push(Slot {
                name: node
                    .schema
                    .get(next)
                    .map_or_else(String::new, |column| column.name.clone()),
                type_oid: node
                    .schema
                    .get(next)
                    .map_or_else(|| aggregate.expr_type(), |column| column.type_oid),
                var: None,
                key: Some(aggregate.clone()),
            });
            next += 1;
        }
        slots.push(Slot {
            name: node
                .schema
                .get(next)
                .map_or_else(|| "grouping".to_owned(), |column| column.name.clone()),
            type_oid: OID_INT4,
            var: None,
            key: None,
        });
        Self {
            slots,
            grouping: Some(GroupingInfo {
                column: next,
                group_by: node.group_by.clone(),
            }),
        }
    }

    /// Finds the column that computes `expr`.
    pub fn resolve(&self, expr: &Expr) -> Option<usize> {
        if let Expr::Var(var) = expr {
            if let Some(index) = self
                .slots
                .iter()
                .position(|slot| slot.var == Some((var.varno, var.varattno)))
            {
                return Some(index);
            }
        }
        if let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.key.as_ref() == Some(expr))
        {
            return Some(index);
        }
        if let Expr::Var(var) = expr {
            let mut matches = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.name == var.name);
            if let Some((index, _)) = matches.next() {
                if matches.next().is_none() {
                    return Some(index);
                }
            }
        }
        None
    }

    /// Renders the layout as plan columns (names and types only).
    pub fn as_plan_columns(&self) -> Vec<PlanColumn> {
        self.slots
            .iter()
            .map(|slot| PlanColumn::new(slot.name.clone(), slot.type_oid))
            .collect()
    }

    /// Finds a column by range-table/attribute pair, falling back to a
    /// unique name match.
    pub fn index_for(&self, varno: usize, attnum: i16, name: &str) -> Option<usize> {
        if let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.var == Some((varno, attnum)))
        {
            return Some(index);
        }
        let mut matches = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.name == name);
        match (matches.next(), matches.next()) {
            (Some((index, _)), None) => Some(index),
            _ => None,
        }
    }
}

/// Builds a column-reference expression.
fn var_expr(varno: usize, varattno: i16, name: &str, var_type: u32) -> Expr {
    Expr::Var(Var {
        varno,
        varattno,
        relation: String::new(),
        name: name.to_owned(),
        var_type,
        varlevelsup: 0,
    })
}

/// A compiled `ON EMPTY`/`ON ERROR` behavior of a SQL/JSON function.
#[derive(Clone, Debug)]
struct CompiledJsonBehavior {
    kind: JsonBehaviorKind,
    expr: Option<Box<CompiledExpr>>,
}

/// The kind of a compiled expression.
#[derive(Clone, Debug)]
enum ExprKind {
    Column(usize),
    Literal(Datum),
    Function {
        name: String,
        args: Vec<CompiledExpr>,
        user_defined: bool,
    },
    Cast {
        arg: Box<CompiledExpr>,
        target: u32,
        typmod: i32,
    },
    BoolAnd(Vec<CompiledExpr>),
    BoolOr(Vec<CompiledExpr>),
    Not(Box<CompiledExpr>),
    IsNull {
        arg: Box<CompiledExpr>,
        negated: bool,
    },
    IsBool {
        arg: Box<CompiledExpr>,
        value: Option<bool>,
        negated: bool,
    },
    IsDistinctFrom {
        left: Box<CompiledExpr>,
        right: Box<CompiledExpr>,
        negated: bool,
    },
    Between {
        expr: Box<CompiledExpr>,
        low: Box<CompiledExpr>,
        high: Box<CompiledExpr>,
        negated: bool,
        symmetric: bool,
    },
    InList {
        expr: Box<CompiledExpr>,
        list: Vec<CompiledExpr>,
        negated: bool,
    },
    Like {
        expr: Box<CompiledExpr>,
        pattern: Box<CompiledExpr>,
        escape: Option<Box<CompiledExpr>>,
        case_insensitive: bool,
        similar: bool,
        negated: bool,
    },
    Subscript {
        expr: Box<CompiledExpr>,
        lower: Option<Box<CompiledExpr>>,
        upper: Option<Box<CompiledExpr>>,
        is_slice: bool,
    },
    Row(Vec<CompiledExpr>),
    Composite {
        fields: Vec<CompiledExpr>,
    },
    FieldAccess {
        expr: Box<CompiledExpr>,
        index: usize,
        field_type: u32,
    },
    RowCompare {
        op: OpKind,
        left: Box<CompiledExpr>,
        right: Box<CompiledExpr>,
    },
    RowIsNull {
        arg: Box<CompiledExpr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<CompiledExpr>>,
        whens: Vec<(CompiledExpr, CompiledExpr)>,
        else_result: Option<Box<CompiledExpr>>,
    },
    Coalesce(Vec<CompiledExpr>),
    NullIf {
        left: Box<CompiledExpr>,
        right: Box<CompiledExpr>,
    },
    Greatest(Vec<CompiledExpr>),
    Least(Vec<CompiledExpr>),
    Array {
        elements: Vec<CompiledExpr>,
        element_type: u32,
    },
    QuantifiedArray {
        op: OpKind,
        all: bool,
        left: Box<CompiledExpr>,
        array: Box<CompiledExpr>,
    },
    Subquery {
        entry: usize,
        scope: Rc<SubqueryScope>,
        test: Option<Box<CompiledExpr>>,
        param_exprs: Vec<CompiledExpr>,
        negated: bool,
        compare: Option<OpKind>,
        all: bool,
    },
    Grouping {
        mask: Box<CompiledExpr>,
        positions: Vec<(usize, usize)>,
    },
    JsonFunction {
        kind: JsonFuncKind,
        context: Box<CompiledExpr>,
        path: Box<CompiledExpr>,
        on_empty: CompiledJsonBehavior,
        on_error: CompiledJsonBehavior,
    },
    JsonRecord {
        kind: JsonRecordKind,
        is_jsonb: bool,
        base: Option<Box<CompiledExpr>>,
        json: Box<CompiledExpr>,
        fields: Vec<RecordField>,
    },
}

/// Extra semantics of a compiled subquery test.
#[derive(Clone, Debug, Default)]
struct SubqueryOptions {
    negated: bool,
    compare: Option<OpKind>,
    all: bool,
}

/// A shared user-function callback attached to a compiled expression.
#[derive(Clone)]
struct UserFunctions(Rc<dyn UserFunctionProvider>);

impl std::fmt::Debug for UserFunctions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserFunctions")
    }
}

/// A scalar function resolved once at compile time for the fast path.
///
/// The cached pointer bypasses per-row name resolution, overload selection
/// and argument cloning in [`Registry::call`]. It is only used for rows whose
/// arguments are all non-NULL and whose runtime type OIDs exactly match the
/// static argument types used for resolution; every other row goes through
/// the full registry path.
#[derive(Clone, Debug)]
pub(crate) struct FastScalar {
    /// The resolved scalar implementation.
    func: ScalarFn,
    /// The static argument type OIDs the function was resolved with.
    arg_oids: Vec<u32>,
}

impl FastScalar {
    /// Whether `datums` can call the cached implementation directly.
    ///
    /// NULL arguments are excluded: runtime overload resolution treats a
    /// NULL's type as unknown, so the registry path remains authoritative for
    /// rows containing NULLs.
    fn matches(&self, datums: &[Datum]) -> bool {
        datums.len() == self.arg_oids.len()
            && datums
                .iter()
                .zip(self.arg_oids.iter())
                .all(|(value, expected)| !value.is_null() && value.type_oid() == *expected)
    }
}

/// An expression compiled against a [`Layout`], ready to evaluate over
/// batches.
#[derive(Clone, Debug)]
pub(crate) struct CompiledExpr {
    kind: ExprKind,
    type_oid: u32,
    registry: Rc<Registry>,
    user_functions: Option<UserFunctions>,
    fast_scalar: Option<FastScalar>,
}

impl CompiledExpr {
    /// Wraps a kind with its result type and registry.
    fn new(kind: ExprKind, type_oid: u32, registry: Rc<Registry>) -> Self {
        Self {
            kind,
            type_oid,
            registry,
            user_functions: None,
            fast_scalar: None,
        }
    }

    /// Attaches a user-function callback to this expression.
    fn with_user_functions(mut self, provider: Option<Rc<dyn UserFunctionProvider>>) -> Self {
        self.user_functions = provider.map(UserFunctions);
        self
    }

    /// Returns the expression's result type OID.
    pub fn type_oid(&self) -> u32 {
        self.type_oid
    }

    /// Returns the source column index for a plain column reference.
    pub(crate) fn column_index(&self) -> Option<usize> {
        match &self.kind {
            ExprKind::Column(index) => Some(*index),
            _ => None,
        }
    }

    /// Evaluates the expression, borrowing a batch column when possible.
    ///
    /// This avoids cloning the backing vector for plain column references.
    pub(crate) fn eval_ref<'a>(&'a self, batch: &'a Batch) -> Result<Cow<'a, Vector>, ExecError> {
        match &self.kind {
            ExprKind::Column(index) => batch.column(*index).map(Cow::Borrowed).ok_or_else(|| {
                ExecError::InvalidBatch(format!(
                    "expression references column {index} but the batch has {} columns",
                    batch.width()
                ))
            }),
            _ => self.eval(batch).map(Cow::Owned),
        }
    }

    /// Evaluates the expression over every row of `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when a referenced column is missing, a function
    /// fails, or a value has an unexpected type.
    pub fn eval(&self, batch: &Batch) -> Result<Vector, ExecError> {
        match &self.kind {
            ExprKind::Column(index) => batch.column(*index).cloned().ok_or_else(|| {
                ExecError::InvalidBatch(format!(
                    "expression references column {index} but the batch has {} columns",
                    batch.width()
                ))
            }),
            ExprKind::Literal(value) => Ok(Vector::constant(value.clone(), batch.len())),
            ExprKind::Function {
                name,
                args,
                user_defined,
            } => {
                let arg_vectors = args
                    .iter()
                    .map(|arg| arg.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(batch.len());
                let mut datums: Vec<Datum> = Vec::with_capacity(arg_vectors.len());
                for row in 0..batch.len() {
                    datums.clear();
                    for vector in &arg_vectors {
                        datums.push(vector.get(row).unwrap_or(Datum::Null));
                    }
                    let value = match self.fast_scalar.as_ref() {
                        Some(fast) if fast.matches(&datums) => {
                            (fast.func)(&datums).map_err(ExecError::Function)?
                        }
                        _ if *user_defined => self
                            .user_functions
                            .as_ref()
                            .ok_or_else(|| {
                                ExecError::Function(rusty_funcs::FuncError::UndefinedFunction {
                                    name: name.clone(),
                                    args: datums.iter().map(Datum::type_oid).collect(),
                                })
                            })?
                            .0
                            .call(name, &datums)?,
                        _ => self
                            .registry
                            .call(name, &datums)
                            .map_err(ExecError::Function)?,
                    };
                    out.push(value);
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Cast {
                arg,
                target,
                typmod,
            } => {
                let vector = arg.eval_ref(batch)?;
                let datums: Vec<Datum> = (0..batch.len())
                    .map(|row| {
                        rusty_funcs::cast_with_typmod(
                            &vector.get(row).unwrap_or(Datum::Null),
                            *target,
                            *typmod,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(ExecError::Function)?;
                Vector::try_from_datums(&datums, *target)
            }
            ExprKind::BoolAnd(args) => self.eval_bool(args, batch, true),
            ExprKind::BoolOr(args) => self.eval_bool(args, batch, false),
            ExprKind::Not(arg) => {
                let vector = arg.eval_ref(batch)?;
                let values = (0..batch.len())
                    .map(|row| match bool_at(&vector, row)? {
                        Some(value) => Ok(Some(!value)),
                        None => Ok(None),
                    })
                    .collect::<Result<Vec<_>, ExecError>>()?;
                Ok(Vector::Bool(values))
            }
            ExprKind::IsNull { arg, negated } => {
                let vector = arg.eval_ref(batch)?;
                let values = (0..batch.len())
                    .map(|row| Some(vector.is_null(row) != *negated))
                    .collect();
                Ok(Vector::Bool(values))
            }
            ExprKind::IsBool {
                arg,
                value,
                negated,
            } => {
                let vector = arg.eval_ref(batch)?;
                let mut values = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let actual = match vector.get(row).unwrap_or(Datum::Null) {
                        Datum::Null => None,
                        Datum::Bool(actual) => Some(actual),
                        other => {
                            return Err(ExecError::Type(format!(
                                "IS TRUE/FALSE/UNKNOWN expects boolean, got {}",
                                other.type_name()
                            )));
                        }
                    };
                    let matched = match value {
                        Some(expected) => actual == Some(*expected),
                        None => actual.is_none(),
                    };
                    values.push(Some(matched != *negated));
                }
                Ok(Vector::Bool(values))
            }
            ExprKind::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let left = left.eval_ref(batch)?;
                let right = right.eval_ref(batch)?;
                let mut values = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let left = left.get(row).unwrap_or(Datum::Null);
                    let right = right.get(row).unwrap_or(Datum::Null);
                    let distinct = match (left.is_null(), right.is_null()) {
                        (true, true) => false,
                        (true, false) | (false, true) => true,
                        (false, false) => !values_equal(&self.registry, &left, &right)?,
                    };
                    values.push(Some(distinct != *negated));
                }
                Ok(Vector::Bool(values))
            }
            ExprKind::Between {
                expr,
                low,
                high,
                negated,
                symmetric,
            } => {
                let expr = expr.eval_ref(batch)?;
                let low = low.eval_ref(batch)?;
                let high = high.eval_ref(batch)?;
                let mut values = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let value = expr.get(row).unwrap_or(Datum::Null);
                    let mut lower = low.get(row).unwrap_or(Datum::Null);
                    let mut upper = high.get(row).unwrap_or(Datum::Null);
                    if *symmetric
                        && !lower.is_null()
                        && !upper.is_null()
                        && compare_values(&self.registry, &lower, &upper)? == Ordering::Greater
                    {
                        std::mem::swap(&mut lower, &mut upper);
                    }
                    let ge_low = compare_three(&self.registry, &value, &lower, Ordering::is_ge)?;
                    let le_high = compare_three(&self.registry, &value, &upper, Ordering::is_le)?;
                    let between = and_three(ge_low, le_high);
                    values.push(if *negated {
                        not_three(between)
                    } else {
                        between
                    });
                }
                Ok(Vector::Bool(values))
            }
            ExprKind::InList {
                expr,
                list,
                negated,
            } => {
                let expr = expr.eval_ref(batch)?;
                let lists = list
                    .iter()
                    .map(|item| item.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut values = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let value = expr.get(row).unwrap_or(Datum::Null);
                    let mut result = Some(false);
                    for list in &lists {
                        let item = list.get(row).unwrap_or(Datum::Null);
                        let equal = compare_three(&self.registry, &value, &item, Ordering::is_eq)?;
                        result = or_three(result, equal);
                        if result == Some(true) {
                            break;
                        }
                    }
                    values.push(if *negated { not_three(result) } else { result });
                }
                Ok(Vector::Bool(values))
            }
            ExprKind::Like {
                expr,
                pattern,
                escape,
                case_insensitive,
                similar,
                negated,
            } => {
                let expr = expr.eval_ref(batch)?;
                let pattern = pattern.eval_ref(batch)?;
                let escape = escape
                    .as_ref()
                    .map(|escape| escape.eval_ref(batch))
                    .transpose()?;
                let name = match (*similar, *case_insensitive, escape.is_some()) {
                    (true, _, true) => "similar_to_escape",
                    (true, _, false) => "similar_to",
                    (false, true, true) => "ilike_escape",
                    (false, true, false) => "ilike",
                    (false, false, true) => "like_escape",
                    (false, false, false) => "like",
                };
                let mut values = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let text = expr.get(row).unwrap_or(Datum::Null);
                    let pattern = pattern.get(row).unwrap_or(Datum::Null);
                    if text.is_null() || pattern.is_null() {
                        values.push(None);
                        continue;
                    }
                    let mut args = vec![text, pattern];
                    if let Some(escape) = &escape {
                        args.push(escape.get(row).unwrap_or(Datum::Null));
                    }
                    let matched = self
                        .registry
                        .call(name, &args)
                        .map_err(ExecError::Function)?;
                    let matched = match matched {
                        Datum::Bool(value) => value,
                        Datum::Null => {
                            values.push(None);
                            continue;
                        }
                        other => {
                            return Err(ExecError::Type(format!(
                                "pattern match returned {} instead of boolean",
                                other.type_name()
                            )));
                        }
                    };
                    values.push(Some(if *negated { !matched } else { matched }));
                }
                Ok(Vector::Bool(values))
            }
            ExprKind::Subscript {
                expr,
                lower,
                upper,
                is_slice,
            } => {
                let array = expr.eval_ref(batch)?;
                let lower = lower
                    .as_ref()
                    .map(|item| item.eval_ref(batch))
                    .transpose()?;
                let upper = upper
                    .as_ref()
                    .map(|item| item.eval_ref(batch))
                    .transpose()?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let base = array.get(row).unwrap_or(Datum::Null);
                    if base.is_null() {
                        out.push(Datum::Null);
                        continue;
                    }
                    let Datum::Array(values) = base else {
                        return Err(ExecError::Type(format!(
                            "cannot subscript type {}",
                            base.type_name()
                        )));
                    };
                    if *is_slice {
                        let start = match &lower {
                            Some(vector) => {
                                match subscript_index(vector.get(row).unwrap_or(Datum::Null))? {
                                    Some(index) => index,
                                    None => {
                                        out.push(Datum::Null);
                                        continue;
                                    }
                                }
                            }
                            None => 1,
                        };
                        let end = match &upper {
                            Some(vector) => {
                                match subscript_index(vector.get(row).unwrap_or(Datum::Null))? {
                                    Some(index) => index,
                                    None => {
                                        out.push(Datum::Null);
                                        continue;
                                    }
                                }
                            }
                            None => values.len() as i64,
                        };
                        let start = start.max(1);
                        let end = end.min(values.len() as i64);
                        if start > end {
                            out.push(Datum::Array(Vec::new()));
                        } else {
                            out.push(Datum::Array(
                                values[(start - 1) as usize..end as usize].to_vec(),
                            ));
                        }
                    } else {
                        let index = match &lower {
                            Some(vector) => {
                                subscript_index(vector.get(row).unwrap_or(Datum::Null))?
                            }
                            None => Some(1),
                        };
                        let value = match index {
                            Some(index) if index >= 1 && index <= values.len() as i64 => {
                                values[(index - 1) as usize].clone()
                            }
                            _ => Datum::Null,
                        };
                        out.push(value);
                    }
                }
                Ok(Vector::Datum(out.into_iter().map(Some).collect()))
            }
            ExprKind::Row(items) => {
                let vectors = items
                    .iter()
                    .map(|item| item.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let values: Vec<Datum> = vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    out.push(Some(Datum::Array(values)));
                }
                Ok(Vector::Datum(out))
            }
            ExprKind::Composite { fields } => {
                let vectors = fields
                    .iter()
                    .map(|field| field.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let datums: Vec<Datum> = vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    out.push(Some(Datum::Text(rusty_types::composite::format(&datums))));
                }
                Ok(Vector::Datum(out))
            }
            ExprKind::FieldAccess {
                expr,
                index,
                field_type,
            } => {
                let vector = expr.eval_ref(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let value = vector.get(row).unwrap_or(Datum::Null);
                    let field = match value {
                        Datum::Null => Datum::Null,
                        Datum::Text(text) => {
                            let parsed = rusty_types::composite::parse(&text)
                                .map_err(|error| ExecError::Type(error.to_string()))?;
                            match parsed.get(*index).cloned().flatten() {
                                None => Datum::Null,
                                Some(text) => {
                                    if *field_type == OID_INVALID
                                        || *field_type == OID_UNKNOWN
                                        || *field_type == OID_TEXT
                                    {
                                        Datum::Text(text)
                                    } else {
                                        cast(&Datum::Text(text), *field_type)
                                            .map_err(ExecError::Function)?
                                    }
                                }
                            }
                        }
                        Datum::Array(values) => values.get(*index).cloned().unwrap_or(Datum::Null),
                        other => {
                            return Err(ExecError::Type(format!(
                                "cannot extract field from type {}",
                                other.type_name()
                            )));
                        }
                    };
                    out.push(Some(field));
                }
                Ok(Vector::Datum(out))
            }
            ExprKind::RowCompare { op, left, right } => {
                let left = left.eval_ref(batch)?;
                let right = right.eval_ref(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let left_value = left.get(row).unwrap_or(Datum::Null);
                    let right_value = right.get(row).unwrap_or(Datum::Null);
                    out.push(compare_rows(
                        &self.registry,
                        *op,
                        &left_value,
                        &right_value,
                    )?);
                }
                Ok(Vector::Bool(out))
            }
            ExprKind::RowIsNull { arg, negated } => {
                let arg = arg.eval_ref(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let value = arg.get(row).unwrap_or(Datum::Null);
                    let is_null = match value {
                        Datum::Null => true,
                        Datum::Array(values) => values.iter().all(Datum::is_null),
                        _ => false,
                    };
                    out.push(Some(is_null != *negated));
                }
                Ok(Vector::Bool(out))
            }
            ExprKind::Case {
                operand,
                whens,
                else_result,
            } => {
                let len = batch.len();
                let mut out = vec![Datum::Null; len];
                let mut remaining: Vec<usize> = (0..len).collect();
                let operand = match operand {
                    Some(operand) if !whens.is_empty() => Some(operand.eval(batch)?),
                    _ => None,
                };
                for (when, then) in whens {
                    if remaining.is_empty() {
                        break;
                    }
                    let mut mask = vec![false; len];
                    for &row in &remaining {
                        mask[row] = true;
                    }
                    let filtered = batch.filter(&mask);
                    let condition_vector = when.eval(&filtered)?;
                    let mut matched = vec![false; len];
                    let mut next = Vec::with_capacity(remaining.len());
                    for (position, &row) in remaining.iter().enumerate() {
                        let condition = match &operand {
                            Some(operand) => {
                                let left = operand.get(row).unwrap_or(Datum::Null);
                                let right = condition_vector.get(position).unwrap_or(Datum::Null);
                                !left.is_null()
                                    && !right.is_null()
                                    && compare_values(&self.registry, &left, &right)?
                                        == Ordering::Equal
                            }
                            None => match condition_vector.get(position).unwrap_or(Datum::Null) {
                                Datum::Bool(value) => value,
                                Datum::Null => false,
                                other => {
                                    return Err(ExecError::Type(format!(
                                        "CASE/WHEN condition must be boolean, got {}",
                                        other.type_name()
                                    )));
                                }
                            },
                        };
                        if condition {
                            matched[row] = true;
                        } else {
                            next.push(row);
                        }
                    }
                    if matched.iter().any(|value| *value) {
                        let then_batch = batch.filter(&matched);
                        let then_vector = then.eval(&then_batch)?;
                        let mut position = 0;
                        for row in 0..len {
                            if matched[row] {
                                out[row] = then_vector.get(position).unwrap_or(Datum::Null);
                                position += 1;
                            }
                        }
                    }
                    remaining = next;
                }
                if !remaining.is_empty() {
                    if let Some(else_result) = else_result {
                        let mut mask = vec![false; len];
                        for &row in &remaining {
                            mask[row] = true;
                        }
                        let else_batch = batch.filter(&mask);
                        let else_vector = else_result.eval(&else_batch)?;
                        for (position, &row) in remaining.iter().enumerate() {
                            out[row] = else_vector.get(position).unwrap_or(Datum::Null);
                        }
                    }
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Coalesce(args) => {
                let len = batch.len();
                let mut out = vec![Datum::Null; len];
                let mut remaining: Vec<usize> = (0..len).collect();
                for arg in args {
                    if remaining.is_empty() {
                        break;
                    }
                    let mut mask = vec![false; len];
                    for &row in &remaining {
                        mask[row] = true;
                    }
                    let filtered = batch.filter(&mask);
                    let vector = arg.eval(&filtered)?;
                    let mut next = Vec::with_capacity(remaining.len());
                    for (position, &row) in remaining.iter().enumerate() {
                        let value = vector.get(position).unwrap_or(Datum::Null);
                        if value.is_null() {
                            next.push(row);
                        } else {
                            out[row] = value;
                        }
                    }
                    remaining = next;
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::NullIf { left, right } => {
                let left = left.eval_ref(batch)?;
                let right = right.eval_ref(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let left_value = left.get(row).unwrap_or(Datum::Null);
                    let right_value = right.get(row).unwrap_or(Datum::Null);
                    let equal = !left_value.is_null()
                        && !right_value.is_null()
                        && values_equal(&self.registry, &left_value, &right_value)?;
                    out.push(if equal { Datum::Null } else { left_value });
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Greatest(args) | ExprKind::Least(args) => {
                let greatest = matches!(self.kind, ExprKind::Greatest(_));
                let vectors = args
                    .iter()
                    .map(|arg| arg.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let mut best: Option<Datum> = None;
                    for vector in &vectors {
                        let candidate = vector.get(row).unwrap_or(Datum::Null);
                        if candidate.is_null() {
                            continue;
                        }
                        best = Some(match best {
                            None => candidate,
                            Some(current) => {
                                let ordering =
                                    compare_values(&self.registry, &candidate, &current)?;
                                let take = if greatest {
                                    ordering == Ordering::Greater
                                } else {
                                    ordering == Ordering::Less
                                };
                                if take { candidate } else { current }
                            }
                        });
                    }
                    out.push(best.unwrap_or(Datum::Null));
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Array {
                elements,
                element_type,
            } => {
                let _ = element_type;
                let vectors = elements
                    .iter()
                    .map(|element| element.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let values: Vec<Datum> = vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    out.push(Some(Datum::Array(values)));
                }
                Ok(Vector::Datum(out))
            }
            ExprKind::QuantifiedArray {
                op,
                all,
                left,
                array,
            } => {
                let left = left.eval_ref(batch)?;
                let array = array.eval_ref(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let tested = left.get(row).unwrap_or(Datum::Null);
                    match array.get(row).unwrap_or(Datum::Null) {
                        Datum::Null => out.push(Datum::Null),
                        Datum::Array(elements) => {
                            let rows: Vec<Vec<Datum>> =
                                elements.into_iter().map(|element| vec![element]).collect();
                            out.push(quantifier(&self.registry, tested, *op, &rows, *all)?);
                        }
                        other => {
                            return Err(ExecError::Type(format!(
                                "ANY/ALL expects an array, got {}",
                                other.type_name()
                            )));
                        }
                    }
                }
                Vector::try_from_datums(&out, OID_BOOL)
            }
            ExprKind::JsonRecord {
                kind,
                is_jsonb,
                base,
                json,
                fields,
            } => {
                let base_vector = base.as_ref().map(|base| base.eval(batch)).transpose()?;
                let json_vector = json.eval(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let base_value = base_vector
                        .as_ref()
                        .and_then(|vector| vector.get(row));
                    let json_value = json_vector.get(row).unwrap_or(Datum::Null);
                    let value = eval_json_record(
                        *kind,
                        *is_jsonb,
                        fields,
                        base_value.as_ref(),
                        &json_value,
                    )
                    .map_err(ExecError::Function)?;
                    out.push(value);
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::JsonFunction {
                kind,
                context,
                path,
                on_empty,
                on_error,
            } => {
                let context_vector = context.eval(batch)?;
                let path_vector = path.eval(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let context_value = context_vector.get(row).unwrap_or(Datum::Null);
                    let path_value = path_vector.get(row).unwrap_or(Datum::Null);
                    let outcome =
                        eval_json_function(*kind, &context_value, &path_value, self.type_oid)
                            .map_err(ExecError::Function)?;
                    let resolved =
                        resolve_json_outcome(outcome, on_empty.kind, on_error.kind, self.type_oid)
                            .map_err(ExecError::Function)?;
                    let value = match resolved {
                        ResolvedJsonOutcome::Value(value) => value,
                        ResolvedJsonOutcome::DefaultEmpty => {
                            eval_json_default(on_empty, batch, row)?
                        }
                        ResolvedJsonOutcome::DefaultError => {
                            eval_json_default(on_error, batch, row)?
                        }
                    };
                    out.push(value);
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Grouping { mask, positions } => {
                let mask_vector = mask.eval(batch)?;
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let source = match mask_vector.get(row).unwrap_or(Datum::Null) {
                        Datum::Int4(value) => value as u32,
                        Datum::Int8(value) => value as u32,
                        Datum::Null => 0,
                        other => {
                            return Err(ExecError::Type(format!(
                                "GROUPING mask must be integer, got {}",
                                other.type_name()
                            )));
                        }
                    };
                    let mut result = 0u32;
                    for (source_bit, target_bit) in positions {
                        if *source_bit < 32
                            && source & (1u32 << *source_bit) != 0
                            && *target_bit < 32
                        {
                            result |= 1u32 << *target_bit;
                        }
                    }
                    out.push(Datum::Int4(result as i32));
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
            ExprKind::Subquery {
                entry,
                scope,
                test,
                param_exprs,
                negated,
                compare,
                all,
            } => {
                let test_vector = test.as_ref().map(|test| test.eval(batch)).transpose()?;
                let param_vectors = param_exprs
                    .iter()
                    .map(|param| param.eval(batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let kind = scope.entry(*entry).kind;
                let params = scope.entry(*entry).params.clone();
                let mut out = Vec::with_capacity(batch.len());
                for row in 0..batch.len() {
                    let outer: Vec<(Var, Datum)> = params
                        .iter()
                        .enumerate()
                        .map(|(index, var)| {
                            let value = param_vectors
                                .get(index)
                                .and_then(|vector| vector.get(row))
                                .unwrap_or(Datum::Null);
                            (var.clone(), value)
                        })
                        .collect();
                    let rows = scope.execute(*entry, &outer)?;
                    let tested = test_vector
                        .as_ref()
                        .and_then(|vector| vector.get(row))
                        .unwrap_or(Datum::Null);
                    let value = match kind {
                        SubPlanKind::Scalar => scalar_value(&rows)?,
                        SubPlanKind::Array => Datum::Array(
                            rows.iter()
                                .map(|row| row.first().cloned().unwrap_or(Datum::Null))
                                .collect(),
                        ),
                        SubPlanKind::Exists => Datum::Bool(!rows.is_empty()),
                        SubPlanKind::In => match compare {
                            Some(op) => quantifier(&self.registry, tested, *op, &rows, *all)?,
                            None => {
                                let result =
                                    quantifier(&self.registry, tested, OpKind::Eq, &rows, false)?;
                                if *negated {
                                    negate_three(result)
                                } else {
                                    result
                                }
                            }
                        },
                        SubPlanKind::Any | SubPlanKind::All => {
                            let op = compare.unwrap_or(OpKind::Eq);
                            quantifier(&self.registry, tested, op, &rows, kind == SubPlanKind::All)?
                        }
                    };
                    out.push(value);
                }
                Vector::try_from_datums(&out, self.type_oid)
            }
        }
    }

    /// Evaluates `AND`/`OR` with three-valued logic, evaluating later arguments
    /// only for rows whose result is still undecided.
    fn eval_bool(
        &self,
        args: &[CompiledExpr],
        batch: &Batch,
        conjunction: bool,
    ) -> Result<Vector, ExecError> {
        let len = batch.len();
        let mut values: Vec<Option<bool>> = vec![Some(conjunction); len];
        let mut remaining: Vec<usize> = (0..len).collect();
        for arg in args {
            if remaining.is_empty() {
                break;
            }
            let mut mask = vec![false; len];
            for &row in &remaining {
                mask[row] = true;
            }
            let filtered = batch.filter(&mask);
            let vector = arg.eval(&filtered)?;
            let mut next = Vec::with_capacity(remaining.len());
            for (position, &row) in remaining.iter().enumerate() {
                let value = bool_at(&vector, position)?;
                values[row] = if conjunction {
                    and_three(values[row], value)
                } else {
                    or_three(values[row], value)
                };
                if values[row] != Some(!conjunction) {
                    next.push(row);
                }
            }
            remaining = next;
        }
        Ok(Vector::Bool(values))
    }
}

/// Evaluates a compiled `ON EMPTY`/`ON ERROR` `DEFAULT` expression at one row
/// of `batch`.
fn eval_json_default(
    behavior: &CompiledJsonBehavior,
    batch: &Batch,
    row: usize,
) -> Result<Datum, ExecError> {
    let Some(expr) = &behavior.expr else {
        return Ok(Datum::Null);
    };
    let mut mask = vec![false; batch.len()];
    if let Some(keep) = mask.get_mut(row) {
        *keep = true;
    }
    let single = batch.filter(&mask);
    let vector = expr.eval(&single)?;
    Ok(vector.get(0).unwrap_or(Datum::Null))
}

/// Extracts an integer subscript from a datum.
fn subscript_index(value: Datum) -> Result<Option<i64>, ExecError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Int2(value) => Ok(Some(i64::from(value))),
        Datum::Int4(value) => Ok(Some(i64::from(value))),
        Datum::Int8(value) => Ok(Some(value)),
        Datum::Oid(value) => Ok(Some(i64::from(value))),
        other => Err(ExecError::Type(format!(
            "array subscript must be an integer, got {}",
            other.type_name()
        ))),
    }
}

/// Compares two row values with PostgreSQL's lexicographic NULL semantics.
fn compare_rows(
    registry: &Registry,
    op: OpKind,
    left: &Datum,
    right: &Datum,
) -> Result<Option<bool>, ExecError> {
    let left = match left {
        Datum::Null => return Ok(None),
        Datum::Array(values) => values,
        other => {
            return Err(ExecError::Type(format!(
                "row comparison expects a row, got {}",
                other.type_name()
            )));
        }
    };
    let right = match right {
        Datum::Null => return Ok(None),
        Datum::Array(values) => values,
        other => {
            return Err(ExecError::Type(format!(
                "row comparison expects a row, got {}",
                other.type_name()
            )));
        }
    };
    if left.len() != right.len() {
        return Err(ExecError::Type(
            "cannot compare rows of different lengths".into(),
        ));
    }
    for (left_value, right_value) in left.iter().zip(right) {
        if left_value.is_null() || right_value.is_null() {
            return Ok(None);
        }
        let ordering = compare_values(registry, left_value, right_value)?;
        if ordering == Ordering::Equal {
            continue;
        }
        return Ok(match op {
            OpKind::Eq => Some(false),
            OpKind::NotEq => Some(true),
            OpKind::Lt | OpKind::LtEq => Some(ordering == Ordering::Less),
            OpKind::Gt | OpKind::GtEq => Some(ordering == Ordering::Greater),
            other => {
                return Err(ExecError::Unsupported(format!(
                    "operator {} cannot compare rows",
                    other.symbol()
                )));
            }
        });
    }
    Ok(match op {
        OpKind::Eq | OpKind::LtEq | OpKind::GtEq => Some(true),
        OpKind::NotEq | OpKind::Lt | OpKind::Gt => Some(false),
        other => {
            return Err(ExecError::Unsupported(format!(
                "operator {} cannot compare rows",
                other.symbol()
            )));
        }
    })
}

/// Extracts an optional boolean from a vector row, rejecting other types.
fn bool_at(vector: &Vector, row: usize) -> Result<Option<bool>, ExecError> {
    match vector.get(row).unwrap_or(Datum::Null) {
        Datum::Null => Ok(None),
        Datum::Bool(value) => Ok(Some(value)),
        other => Err(ExecError::Type(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// SQL `AND` of two optional booleans.
fn and_three(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    if left == Some(false) || right == Some(false) {
        Some(false)
    } else if left == Some(true) && right == Some(true) {
        Some(true)
    } else {
        None
    }
}

/// SQL `OR` of two optional booleans.
fn or_three(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    if left == Some(true) || right == Some(true) {
        Some(true)
    } else if left == Some(false) && right == Some(false) {
        Some(false)
    } else {
        None
    }
}

/// SQL `NOT` of an optional boolean.
fn not_three(value: Option<bool>) -> Option<bool> {
    value.map(|value| !value)
}

/// Compares two datums through the registry, treating nulls as unordered.
pub(crate) fn compare_values(
    registry: &Registry,
    left: &Datum,
    right: &Datum,
) -> Result<Ordering, ExecError> {
    if left.is_null() || right.is_null() {
        return Ok(Ordering::Equal);
    }
    let less = registry
        .call("lt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(less, Datum::Bool(true)) {
        return Ok(Ordering::Less);
    }
    let greater = registry
        .call("gt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(greater, Datum::Bool(true)) {
        return Ok(Ordering::Greater);
    }
    Ok(Ordering::Equal)
}

/// Compares two optional values and applies a predicate, with SQL null
/// propagation.
fn compare_three(
    registry: &Registry,
    left: &Datum,
    right: &Datum,
    predicate: fn(Ordering) -> bool,
) -> Result<Option<bool>, ExecError> {
    if left.is_null() || right.is_null() {
        return Ok(None);
    }
    Ok(Some(predicate(compare_values(registry, left, right)?)))
}

/// Returns whether two non-null datums are equal.
fn values_equal(registry: &Registry, left: &Datum, right: &Datum) -> Result<bool, ExecError> {
    match registry
        .call("eq", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?
    {
        Datum::Bool(value) => Ok(value),
        Datum::Null => Ok(false),
        other => Err(ExecError::Type(format!(
            "equality returned {} instead of boolean",
            other.type_name()
        ))),
    }
}

/// Returns the registry name of a comparison operator.
fn comparison_name(op: OpKind) -> Result<&'static str, ExecError> {
    if let Some(name) = op.pattern_function() {
        return Ok(name);
    }
    Ok(match op {
        OpKind::Eq => "eq",
        OpKind::NotEq => "ne",
        OpKind::Lt => "lt",
        OpKind::LtEq => "le",
        OpKind::Gt => "gt",
        OpKind::GtEq => "ge",
        other => {
            return Err(ExecError::Unsupported(format!(
                "operator {} is not a comparison",
                other.symbol()
            )));
        }
    })
}

/// Evaluates `test op ANY/ALL (rows)` with SQL NULL semantics.
fn quantifier(
    registry: &Registry,
    test: Datum,
    op: OpKind,
    rows: &[Vec<Datum>],
    all: bool,
) -> Result<Datum, ExecError> {
    let name = comparison_name(op)?;
    let mut saw_null = false;
    for row in rows {
        let value = row.first().cloned().unwrap_or(Datum::Null);
        match registry
            .call(name, &[test.clone(), value])
            .map_err(ExecError::Function)?
        {
            Datum::Bool(true) => {
                if !all {
                    return Ok(Datum::Bool(true));
                }
            }
            Datum::Bool(false) => {
                if all {
                    return Ok(Datum::Bool(false));
                }
            }
            Datum::Null => saw_null = true,
            other => {
                return Err(ExecError::Type(format!(
                    "comparison returned {} instead of boolean",
                    other.type_name()
                )));
            }
        }
    }
    Ok(if saw_null {
        Datum::Null
    } else {
        Datum::Bool(all)
    })
}

/// Negates a three-valued boolean.
fn negate_three(value: Datum) -> Datum {
    match value {
        Datum::Bool(value) => Datum::Bool(!value),
        other => other,
    }
}

/// Reduces a subquery's rows to one scalar, enforcing the single-row rule.
fn scalar_value(rows: &[Vec<Datum>]) -> Result<Datum, ExecError> {
    match rows.len() {
        0 => Ok(Datum::Null),
        1 => Ok(rows[0].first().cloned().unwrap_or(Datum::Null)),
        count => Err(ExecError::Plan(format!(
            "more than one row returned by a subquery used as an expression ({count} rows)"
        ))),
    }
}

/// Matches `text` against a SQL `LIKE` pattern.
///
/// `%` matches any run of characters, `_` matches exactly one, and a
/// backslash escapes the next character.
#[cfg(test)]
fn like_match(text: &str, pattern: &str, case_insensitive: bool) -> bool {
    #[derive(Clone, Copy)]
    enum Token {
        Any,
        One,
        Literal(char),
    }

    let fold = |value: &str| -> Vec<char> {
        if case_insensitive {
            value.to_lowercase().chars().collect()
        } else {
            value.chars().collect()
        }
    };
    let text = fold(text);
    let pattern = fold(pattern);

    let mut tokens = Vec::with_capacity(pattern.len());
    let mut chars = pattern.iter().copied();
    while let Some(character) = chars.next() {
        match character {
            '\\' => tokens.push(Token::Literal(chars.next().unwrap_or('\\'))),
            '%' => tokens.push(Token::Any),
            '_' => tokens.push(Token::One),
            other => tokens.push(Token::Literal(other)),
        }
    }

    // Classic wildcard DP: dp[i] means the pattern prefix matches text[..i].
    let mut dp = vec![false; text.len() + 1];
    dp[0] = true;
    for token in tokens {
        let mut next = vec![false; text.len() + 1];
        match token {
            Token::Any => {
                let mut seen = false;
                for index in 0..=text.len() {
                    seen = seen || dp[index];
                    next[index] = seen;
                }
            }
            Token::One => {
                if !text.is_empty() {
                    next[1..=text.len()].copy_from_slice(&dp[..text.len()]);
                }
            }
            Token::Literal(expected) => {
                for index in 1..=text.len() {
                    next[index] = dp[index - 1] && text[index - 1] == expected;
                }
            }
        }
        dp = next;
    }
    dp[text.len()]
}

/// One compiled ordering key for an aggregate.
#[derive(Clone, Debug)]
pub(crate) struct CompiledOrderKey {
    /// Key expression.
    pub expr: CompiledExpr,
    /// Sort direction.
    pub ascending: bool,
    /// NULL placement.
    pub nulls_first: bool,
}

/// A compiled aggregate call.
#[derive(Clone, Debug)]
pub(crate) struct CompiledAggregate {
    /// The aggregate implementation selected by the registry.
    pub kind: AggregateKind,
    /// Compiled argument expressions, in the order the aggregate state
    /// consumes them.
    pub args: Vec<CompiledExpr>,
    /// Compiled `FILTER (WHERE ...)`.
    pub filter: Option<CompiledExpr>,
    /// Compiled `ORDER BY` / `WITHIN GROUP` keys.
    pub order_by: Vec<CompiledOrderKey>,
    /// Whether `DISTINCT` was written.
    pub distinct: bool,
    /// Whether an ordered-set aggregate's `WITHIN GROUP` ordering is
    /// descending.
    pub order_descending: bool,
    /// The aggregate's result type OID.
    pub result_type: u32,
}

/// A hashable, canonical form of a datum used for grouping and join keys.
///
/// Numeric-family values map to a shared representation so equal keys hash
/// equally when both sides have already been coerced to a common type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum HashKey {
    /// SQL `NULL`.
    Null,
    /// A boolean.
    Bool(bool),
    /// An integer-family value.
    Int(i128),
    /// A floating-point value, normalized to bits.
    Float(u64),
    /// A text value.
    Text(String),
    /// A binary value.
    Bytes(Vec<u8>),
    /// Any other value: its type OID plus rendered text.
    Other(u32, String),
}

impl HashKey {
    /// Builds a key from a datum.
    pub fn from_datum(value: &Datum) -> Self {
        match value {
            Datum::Null => Self::Null,
            Datum::Bool(value) => Self::Bool(*value),
            Datum::Int2(value) => Self::Int(i128::from(*value)),
            Datum::Int4(value) => Self::Int(i128::from(*value)),
            Datum::Int8(value) => Self::Int(i128::from(*value)),
            Datum::Float4(value) => Self::Float(normalized_bits(f64::from(*value))),
            Datum::Float8(value) => Self::Float(normalized_bits(*value)),
            Datum::Numeric(value) => numeric_key(value),
            Datum::Text(value) => Self::Text(value.clone()),
            Datum::Json(value) | Datum::Jsonb(value) => Self::Text(value.clone()),
            Datum::Bytea(value) => Self::Bytes(value.clone()),
            other => Self::Other(other.type_oid(), other.to_string()),
        }
    }

    /// Builds a composite key from a row.
    pub fn from_row(row: &[Datum]) -> Vec<Self> {
        row.iter().map(Self::from_datum).collect()
    }

    /// Builds a key directly from one row of a vector.
    ///
    /// This matches [`Self::from_datum`] applied to
    /// `vector.get(row).unwrap_or(Datum::Null)`, but reads the typed vector
    /// storage in place, avoiding the intermediate owned [`Datum`] (and its
    /// text/bytea clones) that [`Vector::get`] would allocate.
    pub(crate) fn from_vector(vector: &Vector, row: usize) -> Self {
        if row >= vector.len() {
            return Self::Null;
        }
        match vector {
            Vector::Null(_) => Self::Null,
            Vector::Bool(values) => match values[row] {
                Some(value) => Self::Bool(value),
                None => Self::Null,
            },
            Vector::Int2(values) => match values[row] {
                Some(value) => Self::Int(i128::from(value)),
                None => Self::Null,
            },
            Vector::Int4(values) => match values[row] {
                Some(value) => Self::Int(i128::from(value)),
                None => Self::Null,
            },
            Vector::Int8(values) => match values[row] {
                Some(value) => Self::Int(i128::from(value)),
                None => Self::Null,
            },
            Vector::Float4(values) => match values[row] {
                Some(value) => Self::Float(normalized_bits(f64::from(value))),
                None => Self::Null,
            },
            Vector::Float8(values) => match values[row] {
                Some(value) => Self::Float(normalized_bits(value)),
                None => Self::Null,
            },
            Vector::Numeric(values) => match &values[row] {
                Some(value) => numeric_key(value),
                None => Self::Null,
            },
            Vector::Text(values) => match &values[row] {
                Some(value) => Self::Text(value.clone()),
                None => Self::Null,
            },
            Vector::Bytes(values) => match &values[row] {
                Some(value) => Self::Bytes(value.clone()),
                None => Self::Null,
            },
            Vector::Datum(values) => match &values[row] {
                Some(value) => Self::from_datum(value),
                None => Self::Null,
            },
            Vector::Dictionary { codes, values } => match codes[row] {
                None => Self::Null,
                Some(code) => Self::from_vector(values, code as usize),
            },
        }
    }
}

/// Turns a numeric into a canonical key.
///
/// Numeric equality ignores the display scale (`1.0 = 1.00 = 1`), so the key
/// strips trailing fractional zeros before deciding on the integer form. Values
/// that do not fit an `i128` keep their exact rendered text instead of
/// saturating into a shared key.
fn numeric_key(value: &Numeric) -> HashKey {
    let mut text = value.to_string();
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if !text.contains('.') {
        if let Ok(integer) = text.parse::<i128>() {
            return HashKey::Int(integer);
        }
    }
    HashKey::Text(text)
}

/// Normalizes `NaN` and signed zero so equal floats hash equally.
fn normalized_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else if value == 0.0 {
        0.0f64.to_bits()
    } else {
        value.to_bits()
    }
}

/// Compiles expressions against a layout.
pub(crate) struct ExprCompiler<'a> {
    layout: &'a Layout,
    registry: Rc<Registry>,
    user_functions: Option<Rc<dyn UserFunctionProvider>>,
    params: &'a [Datum],
    subqueries: Option<Rc<SubqueryScope>>,
    outer_bindings: &'a [(Var, Datum)],
}

impl<'a> ExprCompiler<'a> {
    /// Creates a compiler for one layout.
    pub fn new(layout: &'a Layout, registry: Rc<Registry>, params: &'a [Datum]) -> Self {
        Self {
            layout,
            registry,
            user_functions: None,
            params,
            subqueries: None,
            outer_bindings: &[],
        }
    }

    /// Installs the callback used to evaluate user-defined functions.
    pub fn with_user_functions(
        mut self,
        user_functions: Option<Rc<dyn UserFunctionProvider>>,
    ) -> Self {
        self.user_functions = user_functions;
        self
    }

    /// Adds subquery scope and outer-parameter bindings.
    pub fn with_context(
        mut self,
        subqueries: Option<Rc<SubqueryScope>>,
        outer_bindings: &'a [(Var, Datum)],
    ) -> Self {
        self.subqueries = subqueries;
        self.outer_bindings = outer_bindings;
        self
    }

    /// Returns the registry shared with compiled expressions.
    pub fn registry(&self) -> Rc<Registry> {
        Rc::clone(&self.registry)
    }

    /// Compiles an aggregate call, resolving its implementation and argument
    /// types through the registry.
    pub fn compile_aggregate(
        &self,
        aggregate: &AggregateExpr,
    ) -> Result<CompiledAggregate, ExecError> {
        let ordered_set = matches!(
            aggregate.name.as_str(),
            "percentile_cont" | "percentile_disc" | "mode"
        );
        let state_args: Vec<Expr> = if ordered_set && !aggregate.order_by.is_empty() {
            let mut arguments = vec![aggregate.order_by[0].expr.clone()];
            arguments.extend(aggregate.args.iter().cloned());
            arguments
        } else {
            aggregate.args.clone()
        };
        let args = state_args
            .iter()
            .map(|arg| self.compile(arg))
            .collect::<Result<Vec<_>, _>>()?;
        let arg_types: Vec<u32> = args.iter().map(CompiledExpr::type_oid).collect();
        let kind = self
            .registry
            .aggregate_kind(&aggregate.name, &arg_types)
            .map_err(ExecError::Function)?;
        let filter = aggregate
            .filter
            .as_ref()
            .map(|filter| self.compile(filter))
            .transpose()?;
        let order_by = aggregate
            .order_by
            .iter()
            .map(|clause| {
                Ok(CompiledOrderKey {
                    expr: self.compile(&clause.expr)?,
                    ascending: clause.ascending,
                    nulls_first: clause.nulls_first,
                })
            })
            .collect::<Result<Vec<_>, ExecError>>()?;
        Ok(CompiledAggregate {
            kind,
            args,
            filter,
            order_by,
            distinct: aggregate.distinct,
            order_descending: aggregate
                .within_group
                .first()
                .is_some_and(|clause| !clause.ascending),
            result_type: aggregate.result_type,
        })
    }

    /// Compiles one `ON EMPTY`/`ON ERROR` behavior.
    fn compile_json_behavior(
        &self,
        behavior: &Option<JsonBehaviorExpr>,
    ) -> Result<CompiledJsonBehavior, ExecError> {
        let kind = behavior
            .as_ref()
            .map_or(JsonBehaviorKind::Null, |behavior| behavior.kind);
        let expr = match behavior
            .as_ref()
            .and_then(|behavior| behavior.expr.as_deref())
        {
            Some(expr) => Some(Box::new(self.compile(expr)?)),
            None => None,
        };
        Ok(CompiledJsonBehavior { kind, expr })
    }

    /// Compiles one expression.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Plan`] for an unresolvable column or a misplaced
    /// aggregate, [`ExecError::Unsupported`] for expression forms the executor
    /// does not implement, and [`ExecError::Function`] when a function cannot
    /// be resolved.
    pub fn compile(&self, expr: &Expr) -> Result<CompiledExpr, ExecError> {
        if let Expr::Var(var) = expr {
            if var.varlevelsup > 0 {
                if let Some((_, value)) = self
                    .outer_bindings
                    .iter()
                    .find(|(bound, _)| bound.varno == var.varno && bound.varattno == var.varattno)
                {
                    return Ok(CompiledExpr::new(
                        ExprKind::Literal(value.clone()),
                        var.var_type,
                        self.registry(),
                    ));
                }
                return Err(ExecError::Plan(format!(
                    "unbound outer column {} (varno {}, attno {})",
                    var.name, var.varno, var.varattno
                )));
            }
        }
        if !matches!(expr, Expr::Const(_) | Expr::Param(_) | Expr::Default) {
            if let Some(index) = self.layout.resolve(expr) {
                let type_oid = self
                    .layout
                    .type_oid(index)
                    .unwrap_or_else(|| expr.expr_type());
                return Ok(CompiledExpr::new(
                    ExprKind::Column(index),
                    type_oid,
                    self.registry(),
                ));
            }
        }
        match expr {
            Expr::WindowFunc(_) => Err(ExecError::Unsupported(
                "window functions are executed by the WindowAgg operator".to_owned(),
            )),
            Expr::Grouping { args, result_type } => self.compile_grouping(args, *result_type),
            Expr::Var(var) => Err(ExecError::Plan(format!(
                "column {} (varno {}, attno {}) is not available from the input",
                var.name, var.varno, var.varattno
            ))),
            Expr::Const(constant) => {
                let value = self.const_datum(constant)?;
                Ok(CompiledExpr::new(
                    ExprKind::Literal(value),
                    constant.const_type,
                    self.registry(),
                ))
            }
            Expr::Param(param) => {
                let index = usize::try_from(param.number)
                    .ok()
                    .and_then(|number| number.checked_sub(1))
                    .ok_or_else(|| ExecError::Plan("parameter number must be positive".into()))?;
                let value = self.params.get(index).cloned().ok_or_else(|| {
                    ExecError::Plan(format!("no value supplied for parameter ${}", param.number))
                })?;
                let value = if param.param_type == OID_INVALID
                    || param.param_type == OID_UNKNOWN
                    || value.is_null()
                {
                    value
                } else {
                    cast(&value, param.param_type).map_err(ExecError::Function)?
                };
                Ok(CompiledExpr::new(
                    ExprKind::Literal(value),
                    param.param_type,
                    self.registry(),
                ))
            }
            Expr::Op {
                op,
                left,
                right,
                result_type,
            } => {
                if matches!(left.as_ref(), Expr::Row(_)) || matches!(right.as_ref(), Expr::Row(_)) {
                    return Ok(CompiledExpr::new(
                        ExprKind::RowCompare {
                            op: *op,
                            left: Box::new(self.compile(left)?),
                            right: Box::new(self.compile(right)?),
                        },
                        OID_BOOL,
                        self.registry(),
                    ));
                }
                let left = self.compile(left)?;
                let right = self.compile(right)?;
                let name =
                    binary_function_name(*op, *result_type, left.type_oid(), right.type_oid());
                Ok(self.function(name, vec![left, right], *result_type))
            }
            Expr::Unary {
                op,
                expr,
                result_type,
            } => {
                let arg = self.compile(expr)?;
                match op {
                    UnaryKind::Plus => Ok(arg),
                    UnaryKind::Minus => {
                        let name = unary_minus_name(arg.type_oid());
                        Ok(self.function(name, vec![arg], *result_type))
                    }
                    UnaryKind::Not => Ok(self.not(arg)),
                }
            }
            Expr::Bool { op, args } => {
                let args = args
                    .iter()
                    .map(|arg| self.compile(arg))
                    .collect::<Result<Vec<_>, _>>()?;
                let kind = match op {
                    BoolOp::And => ExprKind::BoolAnd(args),
                    BoolOp::Or => ExprKind::BoolOr(args),
                };
                Ok(CompiledExpr::new(kind, OID_BOOL, self.registry()))
            }
            Expr::Not(expr) => {
                let arg = self.compile(expr)?;
                Ok(self.not(arg))
            }
            Expr::IsNull { expr, negated } => {
                let arg = self.compile(expr)?;
                if matches!(&arg.kind, ExprKind::Row(_)) {
                    return Ok(CompiledExpr::new(
                        ExprKind::RowIsNull {
                            arg: Box::new(arg),
                            negated: *negated,
                        },
                        OID_BOOL,
                        self.registry(),
                    ));
                }
                Ok(CompiledExpr::new(
                    ExprKind::IsNull {
                        arg: Box::new(arg),
                        negated: *negated,
                    },
                    OID_BOOL,
                    self.registry(),
                ))
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let arg = self.compile(expr)?;
                Ok(CompiledExpr::new(
                    ExprKind::IsBool {
                        arg: Box::new(arg),
                        value: *value,
                        negated: *negated,
                    },
                    OID_BOOL,
                    self.registry(),
                ))
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => Ok(CompiledExpr::new(
                ExprKind::IsDistinctFrom {
                    left: Box::new(self.compile(left)?),
                    right: Box::new(self.compile(right)?),
                    negated: *negated,
                },
                OID_BOOL,
                self.registry(),
            )),
            Expr::Between {
                expr,
                low,
                high,
                negated,
                symmetric,
            } => Ok(CompiledExpr::new(
                ExprKind::Between {
                    expr: Box::new(self.compile(expr)?),
                    low: Box::new(self.compile(low)?),
                    high: Box::new(self.compile(high)?),
                    negated: *negated,
                    symmetric: *symmetric,
                },
                OID_BOOL,
                self.registry(),
            )),
            Expr::InList {
                expr,
                list,
                negated,
            } => Ok(CompiledExpr::new(
                ExprKind::InList {
                    expr: Box::new(self.compile(expr)?),
                    list: list
                        .iter()
                        .map(|item| self.compile(item))
                        .collect::<Result<Vec<_>, _>>()?,
                    negated: *negated,
                },
                OID_BOOL,
                self.registry(),
            )),
            Expr::Like {
                expr,
                pattern,
                escape,
                case_insensitive,
                similar,
                negated,
            } => Ok(CompiledExpr::new(
                ExprKind::Like {
                    expr: Box::new(self.compile(expr)?),
                    pattern: Box::new(self.compile(pattern)?),
                    escape: escape
                        .as_ref()
                        .map(|escape| self.compile(escape).map(Box::new))
                        .transpose()?,
                    case_insensitive: *case_insensitive,
                    similar: *similar,
                    negated: *negated,
                },
                OID_BOOL,
                self.registry(),
            )),
            Expr::Cast {
                expr,
                target_type,
                typmod,
            } => Ok(CompiledExpr::new(
                ExprKind::Cast {
                    arg: Box::new(self.compile(expr)?),
                    target: *target_type,
                    typmod: *typmod,
                },
                *target_type,
                self.registry(),
            )),
            Expr::Func {
                name,
                args,
                result_type,
            } => {
                let args = args
                    .iter()
                    .map(|arg| self.compile(arg))
                    .collect::<Result<Vec<_>, _>>()?;
                let user_defined = self.user_functions.as_ref().is_some_and(|provider| {
                    let arg_types: Vec<u32> = args.iter().map(CompiledExpr::type_oid).collect();
                    provider.handles(name, &arg_types)
                });
                if user_defined {
                    let kind = ExprKind::Function {
                        name: name.clone(),
                        args,
                        user_defined: true,
                    };
                    Ok(CompiledExpr::new(kind, *result_type, self.registry())
                        .with_user_functions(self.user_functions.clone()))
                } else {
                    Ok(self.function(name.clone(), args, *result_type))
                }
            }
            Expr::JsonFunction {
                kind,
                context,
                path,
                on_empty,
                on_error,
                result_type,
            } => Ok(CompiledExpr::new(
                ExprKind::JsonFunction {
                    kind: *kind,
                    context: Box::new(self.compile(context)?),
                    path: Box::new(self.compile(path)?),
                    on_empty: self.compile_json_behavior(on_empty)?,
                    on_error: self.compile_json_behavior(on_error)?,
                },
                *result_type,
                self.registry(),
            )),
            Expr::JsonRecord {
                call,
                result_type,
            } => Ok(CompiledExpr::new(
                ExprKind::JsonRecord {
                    kind: call.kind,
                    is_jsonb: call.is_jsonb,
                    base: call
                        .base
                        .as_ref()
                        .map(|base| self.compile(base).map(Box::new))
                        .transpose()?,
                    json: Box::new(self.compile(&call.json)?),
                    fields: call.fields.clone(),
                },
                *result_type,
                self.registry(),
            )),
            Expr::Aggregate(aggregate) => Err(ExecError::Plan(format!(
                "aggregate {} is not available from the input",
                aggregate.name
            ))),
            Expr::Case {
                operand,
                whens,
                else_result,
                result_type,
            } => Ok(CompiledExpr::new(
                ExprKind::Case {
                    operand: operand
                        .as_ref()
                        .map(|operand| self.compile(operand).map(Box::new))
                        .transpose()?,
                    whens: whens
                        .iter()
                        .map(|(when, then)| Ok((self.compile(when)?, self.compile(then)?)))
                        .collect::<Result<Vec<_>, ExecError>>()?,
                    else_result: else_result
                        .as_ref()
                        .map(|value| self.compile(value).map(Box::new))
                        .transpose()?,
                },
                *result_type,
                self.registry(),
            )),
            Expr::Coalesce { args, result_type } => Ok(CompiledExpr::new(
                ExprKind::Coalesce(
                    args.iter()
                        .map(|arg| self.compile(arg))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                *result_type,
                self.registry(),
            )),
            Expr::NullIf {
                left,
                right,
                result_type,
            } => Ok(CompiledExpr::new(
                ExprKind::NullIf {
                    left: Box::new(self.compile(left)?),
                    right: Box::new(self.compile(right)?),
                },
                *result_type,
                self.registry(),
            )),
            Expr::Greatest { args, result_type } => Ok(CompiledExpr::new(
                ExprKind::Greatest(
                    args.iter()
                        .map(|arg| self.compile(arg))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                *result_type,
                self.registry(),
            )),
            Expr::Least { args, result_type } => Ok(CompiledExpr::new(
                ExprKind::Least(
                    args.iter()
                        .map(|arg| self.compile(arg))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                *result_type,
                self.registry(),
            )),
            Expr::Subscript {
                expr,
                lower,
                upper,
                is_slice,
                ..
            } => Ok(CompiledExpr::new(
                ExprKind::Subscript {
                    expr: Box::new(self.compile(expr)?),
                    lower: lower
                        .as_ref()
                        .map(|lower| self.compile(lower).map(Box::new))
                        .transpose()?,
                    upper: upper
                        .as_ref()
                        .map(|upper| self.compile(upper).map(Box::new))
                        .transpose()?,
                    is_slice: *is_slice,
                },
                expr.expr_type(),
                self.registry(),
            )),
            Expr::Row(items) => Ok(CompiledExpr::new(
                ExprKind::Row(
                    items
                        .iter()
                        .map(|item| self.compile(item))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                OID_RECORD,
                self.registry(),
            )),
            Expr::Composite { fields, .. } => Ok(CompiledExpr::new(
                ExprKind::Composite {
                    fields: fields
                        .iter()
                        .map(|field| self.compile(field))
                        .collect::<Result<Vec<_>, _>>()?,
                },
                expr.expr_type(),
                self.registry(),
            )),
            Expr::FieldAccess {
                expr: inner,
                index,
                result_type,
                ..
            } => Ok(CompiledExpr::new(
                ExprKind::FieldAccess {
                    expr: Box::new(self.compile(inner)?),
                    index: *index,
                    field_type: *result_type,
                },
                *result_type,
                self.registry(),
            )),
            Expr::Array {
                elements,
                element_type,
            } => Ok(CompiledExpr::new(
                ExprKind::Array {
                    elements: elements
                        .iter()
                        .map(|element| self.compile(element))
                        .collect::<Result<Vec<_>, _>>()?,
                    element_type: *element_type,
                },
                rusty_types::typeio::array_type_oid(*element_type).unwrap_or(*element_type),
                self.registry(),
            )),
            Expr::Default => Err(ExecError::Unsupported(
                "DEFAULT is only valid in INSERT and UPDATE assignments".into(),
            )),
            Expr::ScalarSubquery(_) => {
                self.compile_subquery(&[SubPlanKind::Scalar], None, false, None, expr.expr_type())
            }
            Expr::ArraySubquery(_) => {
                self.compile_subquery(&[SubPlanKind::Array], None, false, None, expr.expr_type())
            }
            Expr::Exists(_) => {
                self.compile_subquery(&[SubPlanKind::Exists], None, false, None, OID_BOOL)
            }
            Expr::InSubquery {
                expr: tested,
                negated,
                ..
            } => {
                let tested = self.compile(tested)?;
                self.compile_subquery(&[SubPlanKind::In], Some(tested), *negated, None, OID_BOOL)
            }
            Expr::AnyAllSubquery {
                op,
                quantifier,
                left,
                ..
            } => {
                let tested = self.compile(left)?;
                let all = matches!(quantifier, AnyAllQuantifier::All);
                let kinds: &[SubPlanKind] = if all {
                    &[SubPlanKind::All]
                } else {
                    &[SubPlanKind::Any]
                };
                self.compile_subquery(kinds, Some(tested), false, Some(*op), OID_BOOL)
            }
            Expr::AnyAllArray {
                op,
                quantifier,
                left,
                array,
                ..
            } => Ok(CompiledExpr::new(
                ExprKind::QuantifiedArray {
                    op: *op,
                    all: matches!(quantifier, AnyAllQuantifier::All),
                    left: Box::new(self.compile(left)?),
                    array: Box::new(self.compile(array)?),
                },
                OID_BOOL,
                self.registry(),
            )),
        }
    }

    /// Builds a scalar function call.
    fn function(&self, name: String, args: Vec<CompiledExpr>, result_type: u32) -> CompiledExpr {
        let arg_oids: Vec<u32> = args.iter().map(CompiledExpr::type_oid).collect();
        let fast_scalar = Self::resolve_fast_scalar(&self.registry, &name, &arg_oids);
        let mut compiled = CompiledExpr::new(
            ExprKind::Function {
                name,
                args,
                user_defined: false,
            },
            result_type,
            self.registry(),
        );
        compiled.fast_scalar = fast_scalar;
        compiled
    }

    /// Resolves the scalar implementation used by the per-row fast path.
    ///
    /// The cached call is valid only when resolution needs no real argument
    /// cast: every declared parameter is either `any` (an identity pass-through
    /// in the registry) or exactly the static argument type. Unknown/`any`
    /// static types, variadic mismatches, implicit-cast signatures and
    /// non-scalar implementations return `None`; those calls keep using
    /// [`Registry::call`].
    fn resolve_fast_scalar(
        registry: &Registry,
        name: &str,
        arg_oids: &[u32],
    ) -> Option<FastScalar> {
        if arg_oids
            .iter()
            .any(|oid| *oid == OID_INVALID || *oid == OID_UNKNOWN || *oid == rusty_funcs::OID_ANY)
        {
            return None;
        }
        let definition = registry.lookup(name, arg_oids).ok()?;
        if definition.kind != FunctionKind::Scalar {
            return None;
        }
        let Implementation::Scalar(func) = definition.implementation else {
            return None;
        };
        let params = definition.args;
        let variadic = params.last() == Some(&rusty_funcs::OID_ANY);
        if variadic {
            if arg_oids.len() + 1 < params.len() {
                return None;
            }
        } else if params.len() != arg_oids.len() {
            return None;
        }
        for (index, actual) in arg_oids.iter().enumerate() {
            let parameter = if variadic {
                params[index.min(params.len() - 1)]
            } else {
                params[index]
            };
            if parameter != rusty_funcs::OID_ANY && parameter != *actual {
                return None;
            }
        }
        Some(FastScalar {
            func,
            arg_oids: arg_oids.to_vec(),
        })
    }

    /// Builds `NOT arg`.
    fn not(&self, arg: CompiledExpr) -> CompiledExpr {
        CompiledExpr::new(ExprKind::Not(Box::new(arg)), OID_BOOL, self.registry())
    }

    /// Compiles a `GROUPING()` expression against the grouping mask column.
    fn compile_grouping(&self, args: &[Expr], result_type: u32) -> Result<CompiledExpr, ExecError> {
        let Some(info) = &self.layout.grouping else {
            return Err(ExecError::Unsupported(
                "GROUPING is only available with GROUPING SETS, ROLLUP or CUBE".to_owned(),
            ));
        };
        let mut positions = Vec::with_capacity(args.len());
        for (out_index, arg) in args.iter().enumerate() {
            let Some(group_index) = info.group_by.iter().position(|group| group == arg) else {
                return Err(ExecError::Plan(
                    "GROUPING argument is not a grouping expression".to_owned(),
                ));
            };
            let source_bit = info.group_by.len().saturating_sub(1 + group_index);
            let target_bit = args.len().saturating_sub(1 + out_index);
            positions.push((source_bit, target_bit));
        }
        let mask = CompiledExpr::new(ExprKind::Column(info.column), OID_INT4, self.registry());
        Ok(CompiledExpr::new(
            ExprKind::Grouping {
                mask: Box::new(mask),
                positions,
            },
            result_type,
            self.registry(),
        ))
    }

    /// Compiles a subquery expression, claiming a matching subplan entry.
    fn compile_subquery(
        &self,
        kinds: &[SubPlanKind],
        test: Option<CompiledExpr>,
        negated: bool,
        compare: Option<OpKind>,
        result_type: u32,
    ) -> Result<CompiledExpr, ExecError> {
        let Some(scope) = &self.subqueries else {
            return Err(ExecError::Plan(
                "subquery expression has no SubPlan context".into(),
            ));
        };
        let entry = scope.take(kinds).ok_or_else(|| {
            ExecError::Plan(format!("no subplan available for {kinds:?} expression"))
        })?;
        self.build_subquery(
            entry,
            Rc::clone(scope),
            test,
            SubqueryOptions {
                negated,
                compare,
                all: false,
            },
            result_type,
        )
    }

    /// Builds a compiled subquery node for one entry.
    fn build_subquery(
        &self,
        entry: usize,
        scope: Rc<SubqueryScope>,
        test: Option<CompiledExpr>,
        options: SubqueryOptions,
        result_type: u32,
    ) -> Result<CompiledExpr, ExecError> {
        let params = scope.entry(entry).params.clone();
        let param_exprs = params
            .iter()
            .map(|param| {
                let mut bound = param.clone();
                bound.varlevelsup = 0;
                self.compile(&Expr::Var(bound))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(CompiledExpr::new(
            ExprKind::Subquery {
                entry,
                scope,
                test: test.map(Box::new),
                param_exprs,
                negated: options.negated,
                compare: options.compare,
                all: options.all,
            },
            result_type,
            self.registry(),
        ))
    }

    /// Converts a planned constant into a datum of its declared type.
    fn const_datum(&self, constant: &Const) -> Result<Datum, ExecError> {
        let base = match &constant.value {
            ConstValue::Null => Datum::Null,
            ConstValue::Boolean(value) => Datum::Bool(*value),
            ConstValue::String(value) => Datum::Text(value.clone()),
            ConstValue::Number(value) => match constant.const_type {
                OID_INVALID | OID_UNKNOWN => match value.parse::<i64>() {
                    Ok(integer) => Datum::Int8(integer),
                    Err(_) => match Numeric::parse(value) {
                        Ok(numeric) => Datum::Numeric(numeric),
                        Err(_) => Datum::Text(value.clone()),
                    },
                },
                _ => Datum::Text(value.clone()),
            },
        };
        if base.is_null()
            || constant.const_type == OID_INVALID
            || constant.const_type == OID_UNKNOWN
        {
            return Ok(base);
        }
        if base.type_oid() == constant.const_type {
            return Ok(base);
        }
        cast(&base, constant.const_type).map_err(ExecError::Function)
    }
}

/// Returns the registry function implementing a binary operator.
pub(crate) fn binary_function_name(
    op: OpKind,
    result_type: u32,
    left_type: u32,
    right_type: u32,
) -> String {
    if let Some(name) = op.pattern_function() {
        return name.into();
    }
    match op {
        OpKind::Eq => "eq".into(),
        OpKind::NotEq => "ne".into(),
        OpKind::Lt => "lt".into(),
        OpKind::LtEq => "le".into(),
        OpKind::Gt => "gt".into(),
        OpKind::GtEq => "ge".into(),
        OpKind::Add | OpKind::Sub | OpKind::Mul | OpKind::Div | OpKind::Mod | OpKind::Exp => {
            arithmetic_name(op, result_type, left_type, right_type)
        }
        other => unreachable!("unhandled operator {}", other.symbol()),
    }
}

/// Returns the registry function implementing an arithmetic operator.
fn arithmetic_name(op: OpKind, result_type: u32, left_type: u32, right_type: u32) -> String {
    if op == OpKind::Exp {
        return "power".into();
    }
    // Date/time operators have dedicated functions.
    match (op, left_type, right_type) {
        (OpKind::Add, OID_DATE, OID_INT4) => return "date_pli".into(),
        (OpKind::Add, OID_INT4, OID_DATE) => return "integer_pl_date".into(),
        (OpKind::Sub, OID_DATE, OID_INT4) => return "date_mii".into(),
        (OpKind::Sub, OID_DATE, OID_DATE) => return "date_mi".into(),
        (OpKind::Add, OID_TIMESTAMP, OID_INTERVAL) => return "timestamp_pl_interval".into(),
        (OpKind::Sub, OID_TIMESTAMP, OID_INTERVAL) => return "timestamp_mi_interval".into(),
        (OpKind::Sub, OID_TIMESTAMP, OID_TIMESTAMP) => return "timestamp_mi".into(),
        (OpKind::Add, OID_TIMESTAMPTZ, OID_INTERVAL) => return "timestamptz_pl_interval".into(),
        (OpKind::Sub, OID_TIMESTAMPTZ, OID_INTERVAL) => return "timestamptz_mi_interval".into(),
        (OpKind::Sub, OID_TIMESTAMPTZ, OID_TIMESTAMPTZ) => return "timestamptz_mi".into(),
        (OpKind::Add, OID_DATE, OID_INTERVAL) => return "date_pl_interval".into(),
        (OpKind::Sub, OID_DATE, OID_INTERVAL) => return "date_mi_interval".into(),
        (OpKind::Add, OID_DATE, OID_TIME) => return "datetime_pl".into(),
        (OpKind::Add, OID_TIME, OID_DATE) => return "timedate_pl".into(),
        (OpKind::Add, OID_DATE, OID_TIMETZ) => return "datetimetz_pl".into(),
        (OpKind::Add, OID_TIMETZ, OID_DATE) => return "timetzdate_pl".into(),
        (OpKind::Add, OID_TIME, OID_INTERVAL) => return "time_pl_interval".into(),
        (OpKind::Sub, OID_TIME, OID_INTERVAL) => return "time_mi_interval".into(),
        (OpKind::Add, OID_INTERVAL, OID_TIME) => return "interval_pl_time".into(),
        (OpKind::Sub, OID_TIME, OID_TIME) => return "time_mi_time".into(),
        (OpKind::Add, OID_TIMETZ, OID_INTERVAL) => return "timetz_pl_interval".into(),
        (OpKind::Sub, OID_TIMETZ, OID_INTERVAL) => return "timetz_mi_interval".into(),
        (OpKind::Add, OID_INTERVAL, OID_TIMETZ) => return "interval_pl_timetz".into(),
        (OpKind::Add, OID_INTERVAL, OID_INTERVAL) => return "interval_pl".into(),
        (OpKind::Sub, OID_INTERVAL, OID_INTERVAL) => return "interval_mi".into(),
        (OpKind::Mul, OID_INTERVAL, OID_FLOAT8) => return "interval_mul".into(),
        (OpKind::Mul, OID_FLOAT8, OID_INTERVAL) => return "float_mul_interval".into(),
        (OpKind::Div, OID_INTERVAL, OID_FLOAT8) => return "interval_div".into(),
        _ => {}
    }
    let family = if matches!(result_type, OID_INVALID | OID_UNKNOWN) {
        if matches!(left_type, OID_INVALID | OID_UNKNOWN) {
            right_type
        } else {
            left_type
        }
    } else {
        result_type
    };
    let suffix = match op {
        OpKind::Add => "pl",
        OpKind::Sub => "mi",
        OpKind::Mul => "mul",
        OpKind::Div => "div",
        OpKind::Mod => "mod",
        _ => "pl",
    };
    match family {
        OID_INT2 => format!("int2{suffix}"),
        OID_INT4 => format!("int4{suffix}"),
        OID_INT8 => format!("int8{suffix}"),
        OID_FLOAT4 => format!("float4{suffix}"),
        OID_FLOAT8 => format!("float8{suffix}"),
        OID_NUMERIC => match op {
            OpKind::Add => "numeric_add".into(),
            OpKind::Sub => "numeric_sub".into(),
            OpKind::Mul => "numeric_mul".into(),
            OpKind::Div => "numeric_div".into(),
            OpKind::Mod => "numeric_mod".into(),
            _ => "numeric_power".into(),
        },
        _ => format!("int4{suffix}"),
    }
}

/// Returns the registry function implementing unary minus.
fn unary_minus_name(type_oid: u32) -> String {
    match type_oid {
        OID_INT2 => "int2um".into(),
        OID_INT4 => "int4um".into(),
        OID_INT8 => "int8um".into(),
        OID_FLOAT4 => "float4um".into(),
        OID_FLOAT8 => "float8um".into(),
        OID_NUMERIC => "numeric_uminus".into(),
        OID_INTERVAL => "interval_um".into(),
        _ => "int4um".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ExprCompiler, HashKey, Layout, like_match};
    use crate::vector::Batch;
    use rusty_funcs::Registry;
    use rusty_planner::plan::PlanColumn;
    use rusty_planner::query::{BoolOp, Const, ConstValue, Expr, OpKind, SortGroupClause, Var};
    use rusty_types::datum::Datum;
    use rusty_types::oid::{OID_BOOL, OID_INT4, OID_TEXT};
    use std::rc::Rc;

    fn scan_layout() -> Layout {
        Layout::from_scan(
            1,
            &[
                PlanColumn::new("id", OID_INT4),
                PlanColumn::new("name", OID_TEXT),
            ],
        )
    }

    fn batch() -> Batch {
        Batch::from_rows(
            &[
                vec![Datum::Int4(1), Datum::Text("a".into())],
                vec![Datum::Int4(2), Datum::Null],
                vec![Datum::Int4(3), Datum::Text("c".into())],
            ],
            &[OID_INT4, OID_TEXT],
        )
        .unwrap()
    }

    fn compiler<'a>(layout: &'a Layout, registry: &Rc<Registry>) -> ExprCompiler<'a> {
        ExprCompiler::new(layout, Rc::clone(registry), &[])
    }

    fn var(attno: i16, name: &str, ty: u32) -> Expr {
        Expr::Var(Var {
            varno: 1,
            varattno: attno,
            relation: "t".into(),
            name: name.into(),
            var_type: ty,
            varlevelsup: 0,
        })
    }

    fn int_const(value: i32) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Number(value.to_string()),
            const_type: OID_INT4,
        })
    }

    fn bool_const(value: bool) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Boolean(value),
            const_type: OID_BOOL,
        })
    }

    fn null_const(ty: u32) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Null,
            const_type: ty,
        })
    }

    /// `1 / 0`, which raises when actually evaluated.
    fn division_by_zero() -> Expr {
        Expr::Op {
            op: OpKind::Div,
            left: Box::new(int_const(1)),
            right: Box::new(int_const(0)),
            result_type: OID_INT4,
        }
    }

    /// `1 / 0 = 0`, which raises when actually evaluated.
    fn equals_zero() -> Expr {
        Expr::Op {
            op: OpKind::Eq,
            left: Box::new(division_by_zero()),
            right: Box::new(int_const(0)),
            result_type: OID_BOOL,
        }
    }

    #[test]
    fn compiles_column_references() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let compiled = compiler(&layout, &registry)
            .compile(&var(2, "name", OID_TEXT))
            .unwrap();
        let result = compiled.eval(&batch()).unwrap();
        assert_eq!(result.get(0), Some(Datum::Text("a".into())));
        assert_eq!(result.get(1), Some(Datum::Null));
    }

    #[test]
    fn unresolved_column_is_a_plan_error() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let error = compiler(&layout, &registry)
            .compile(&var(9, "missing", OID_INT4))
            .unwrap_err();
        assert!(matches!(error, crate::ExecError::Plan(_)));
    }

    #[test]
    fn arithmetic_uses_the_registry() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let expr = Expr::Op {
            op: OpKind::Add,
            left: Box::new(var(1, "id", OID_INT4)),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::Number("10".into()),
                const_type: OID_INT4,
            })),
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&expr).unwrap();
        let result = compiled.eval(&batch()).unwrap();
        assert_eq!(
            result.to_datums(),
            vec![Datum::Int4(11), Datum::Int4(12), Datum::Int4(13)]
        );
    }

    #[test]
    fn strict_functions_propagate_null() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let expr = Expr::Op {
            op: OpKind::Eq,
            left: Box::new(var(2, "name", OID_TEXT)),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::String("a".into()),
                const_type: OID_TEXT,
            })),
            result_type: OID_BOOL,
        };
        let compiled = compiler(&layout, &registry).compile(&expr).unwrap();
        let result = compiled.eval(&batch()).unwrap();
        assert_eq!(
            result.to_datums(),
            vec![Datum::Bool(true), Datum::Null, Datum::Bool(false)]
        );
    }

    #[test]
    fn three_valued_boolean_logic() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        // (name = 'a') AND (id > 0)
        let comparison = Expr::Op {
            op: OpKind::Eq,
            left: Box::new(var(2, "name", OID_TEXT)),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::String("a".into()),
                const_type: OID_TEXT,
            })),
            result_type: OID_BOOL,
        };
        let positive = Expr::Op {
            op: OpKind::Gt,
            left: Box::new(var(1, "id", OID_INT4)),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::Number("0".into()),
                const_type: OID_INT4,
            })),
            result_type: OID_BOOL,
        };
        let and = Expr::Bool {
            op: BoolOp::And,
            args: vec![comparison.clone(), positive.clone()],
        };
        let or = Expr::Bool {
            op: BoolOp::Or,
            args: vec![comparison, positive],
        };
        let and = compiler(&layout, &registry).compile(&and).unwrap();
        assert_eq!(
            and.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(true), Datum::Null, Datum::Bool(false)]
        );
        let or = compiler(&layout, &registry).compile(&or).unwrap();
        assert_eq!(
            or.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]
        );
    }

    #[test]
    fn is_null_and_is_bool() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let is_null = Expr::IsNull {
            expr: Box::new(var(2, "name", OID_TEXT)),
            negated: false,
        };
        let compiled = compiler(&layout, &registry).compile(&is_null).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(false), Datum::Bool(true), Datum::Bool(false)]
        );

        let is_true = Expr::IsBool {
            expr: Box::new(Expr::Const(Const {
                value: ConstValue::Null,
                const_type: OID_BOOL,
            })),
            value: Some(true),
            negated: false,
        };
        let compiled = compiler(&layout, &registry).compile(&is_true).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(false); 3]
        );
    }

    #[test]
    fn in_list_uses_three_valued_logic() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let expr = Expr::InList {
            expr: Box::new(var(1, "id", OID_INT4)),
            list: vec![
                Expr::Const(Const {
                    value: ConstValue::Number("1".into()),
                    const_type: OID_INT4,
                }),
                Expr::Const(Const {
                    value: ConstValue::Null,
                    const_type: OID_INT4,
                }),
            ],
            negated: false,
        };
        let compiled = compiler(&layout, &registry).compile(&expr).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(true), Datum::Null, Datum::Null]
        );
    }

    #[test]
    fn case_and_coalesce_are_lazy() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());

        let case = Expr::Case {
            operand: None,
            whens: vec![
                (bool_const(true), int_const(1)),
                (equals_zero(), int_const(2)),
            ],
            else_result: Some(Box::new(division_by_zero())),
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&case).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Int4(1); 3]
        );

        let case = Expr::Case {
            operand: None,
            whens: vec![(bool_const(false), division_by_zero())],
            else_result: Some(Box::new(int_const(2))),
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&case).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Int4(2); 3]
        );

        let coalesce = Expr::Coalesce {
            args: vec![null_const(OID_INT4), int_const(1), division_by_zero()],
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&coalesce).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Int4(1); 3]
        );
    }

    #[test]
    fn case_still_evaluates_a_selected_branch() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let case = Expr::Case {
            operand: None,
            whens: vec![(bool_const(true), division_by_zero())],
            else_result: Some(Box::new(int_const(2))),
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&case).unwrap();
        assert!(compiled.eval(&batch()).is_err());
    }

    #[test]
    fn boolean_operators_are_lazy() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let and = Expr::Bool {
            op: BoolOp::And,
            args: vec![bool_const(false), equals_zero()],
        };
        let compiled = compiler(&layout, &registry).compile(&and).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(false); 3]
        );

        let or = Expr::Bool {
            op: BoolOp::Or,
            args: vec![bool_const(true), equals_zero()],
        };
        let compiled = compiler(&layout, &registry).compile(&or).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(true); 3]
        );

        let and = Expr::Bool {
            op: BoolOp::And,
            args: vec![null_const(OID_BOOL), bool_const(false), equals_zero()],
        };
        let compiled = compiler(&layout, &registry).compile(&and).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(false); 3]
        );

        let or = Expr::Bool {
            op: BoolOp::Or,
            args: vec![null_const(OID_BOOL), bool_const(true), equals_zero()],
        };
        let compiled = compiler(&layout, &registry).compile(&or).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Bool(true); 3]
        );
    }

    #[test]
    fn case_coalesce_and_nullif() {
        let layout = scan_layout();
        let registry = Rc::new(Registry::bootstrap());
        let case = Expr::Case {
            operand: None,
            whens: vec![(
                Expr::IsNull {
                    expr: Box::new(var(2, "name", OID_TEXT)),
                    negated: false,
                },
                Expr::Const(Const {
                    value: ConstValue::String("missing".into()),
                    const_type: OID_TEXT,
                }),
            )],
            else_result: Some(Box::new(var(2, "name", OID_TEXT))),
            result_type: OID_TEXT,
        };
        let compiled = compiler(&layout, &registry).compile(&case).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![
                Datum::Text("a".into()),
                Datum::Text("missing".into()),
                Datum::Text("c".into())
            ]
        );

        let coalesce = Expr::Coalesce {
            args: vec![
                var(2, "name", OID_TEXT),
                Expr::Const(Const {
                    value: ConstValue::String("fallback".into()),
                    const_type: OID_TEXT,
                }),
            ],
            result_type: OID_TEXT,
        };
        let compiled = compiler(&layout, &registry).compile(&coalesce).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![
                Datum::Text("a".into()),
                Datum::Text("fallback".into()),
                Datum::Text("c".into())
            ]
        );

        let nullif = Expr::NullIf {
            left: Box::new(var(1, "id", OID_INT4)),
            right: Box::new(Expr::Const(Const {
                value: ConstValue::Number("2".into()),
                const_type: OID_INT4,
            })),
            result_type: OID_INT4,
        };
        let compiled = compiler(&layout, &registry).compile(&nullif).unwrap();
        assert_eq!(
            compiled.eval(&batch()).unwrap().to_datums(),
            vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]
        );
    }

    #[test]
    fn like_patterns() {
        assert!(like_match("hello", "h%o", false));
        assert!(like_match("hello", "h_llo", false));
        assert!(!like_match("hello", "H%", false));
        assert!(like_match("HELLO", "h%o", true));
        assert!(like_match("a%b", "a\\%b", false));
        assert!(!like_match("axb", "a\\%b", false));
    }

    #[test]
    fn hash_keys_normalize_numeric_values() {
        assert_eq!(
            HashKey::from_datum(&Datum::Int4(1)),
            HashKey::from_datum(&Datum::Int8(1))
        );
        assert_eq!(
            HashKey::from_datum(&Datum::Float8(0.0)),
            HashKey::from_datum(&Datum::Float8(-0.0))
        );
        assert_ne!(
            HashKey::from_datum(&Datum::Text("1".into())),
            HashKey::from_datum(&Datum::Int4(1))
        );
        // Numeric equality ignores the display scale.
        let one = rusty_types::numeric::Numeric::parse("1").unwrap();
        let one_point_zero = rusty_types::numeric::Numeric::parse("1.0").unwrap();
        let one_point_oh_oh = rusty_types::numeric::Numeric::parse("1.00").unwrap();
        assert_eq!(
            HashKey::from_datum(&Datum::Numeric(one_point_zero)),
            HashKey::from_datum(&Datum::Numeric(one_point_oh_oh))
        );
        assert_eq!(
            HashKey::from_datum(&Datum::Numeric(one)),
            HashKey::from_datum(&Datum::Int4(1))
        );
        let half = rusty_types::numeric::Numeric::parse("0.5").unwrap();
        let half_trailing = rusty_types::numeric::Numeric::parse("0.50").unwrap();
        assert_eq!(
            HashKey::from_datum(&Datum::Numeric(half)),
            HashKey::from_datum(&Datum::Numeric(half_trailing))
        );
    }

    #[test]
    fn project_layout_resolves_output_expressions() {
        let target = rusty_planner::query::TargetEntry {
            resno: 1,
            name: "sum".into(),
            expr: Expr::Op {
                op: OpKind::Add,
                left: Box::new(var(1, "id", OID_INT4)),
                right: Box::new(Expr::Const(Const {
                    value: ConstValue::Number("1".into()),
                    const_type: OID_INT4,
                })),
                result_type: OID_INT4,
            },
        };
        let layout = Layout::from_project(
            &[PlanColumn::new("sum", OID_INT4)],
            std::slice::from_ref(&target),
        );
        assert_eq!(layout.resolve(&target.expr), Some(0));
    }

    #[test]
    fn sort_group_clause_is_just_data() {
        let clause = SortGroupClause {
            expr: var(1, "id", OID_INT4),
            ascending: true,
            nulls_first: false,
        };
        assert!(clause.ascending);
        assert!(!clause.nulls_first);
    }

    #[test]
    fn exact_operator_resolves_a_fast_scalar() {
        let registry = Rc::new(Registry::bootstrap());
        let layout = scan_layout();
        let compiler = compiler(&layout, &registry);
        let predicate = Expr::Op {
            op: OpKind::Gt,
            left: Box::new(var(1, "id", OID_INT4)),
            right: Box::new(int_const(1)),
            result_type: OID_BOOL,
        };
        let compiled = compiler.compile(&predicate).unwrap();
        assert!(
            compiled.fast_scalar.is_some(),
            "exact (int4,int4) operator should resolve to a cached scalar"
        );
        let result = compiled.eval(&batch()).unwrap();
        assert_eq!(
            result,
            crate::vector::Vector::Bool(vec![Some(false), Some(true), Some(true)])
        );
    }

    #[test]
    fn hash_key_from_vector_matches_datum_path() {
        use crate::vector::Vector;
        use rusty_types::numeric::Numeric;

        let vectors: Vec<Vector> = vec![
            Vector::Null(3),
            Vector::Bool(vec![Some(true), None, Some(false)]),
            Vector::Int2(vec![Some(1), None, Some(-2)]),
            Vector::Int4(vec![Some(1), None, Some(-2)]),
            Vector::Int8(vec![Some(1), None, Some(-2)]),
            Vector::Float4(vec![Some(1.5), None, Some(-0.0)]),
            Vector::Float8(vec![Some(1.5), None, Some(f64::NAN)]),
            Vector::Numeric(vec![
                Some(Numeric::parse("1.00").unwrap()),
                None,
                Some(Numeric::parse("2.5").unwrap()),
            ]),
            Vector::Text(vec![Some("abc".into()), None, Some(String::new())]),
            Vector::Bytes(vec![Some(vec![1, 2]), None, Some(Vec::new())]),
            Vector::Datum(vec![
                Some(Datum::Int4(7)),
                None,
                Some(Datum::Text("x".into())),
            ]),
            Vector::Dictionary {
                codes: vec![Some(0), None, Some(1), Some(99)],
                values: Box::new(Vector::Text(vec![Some("a".into()), Some("b".into())])),
            },
        ];
        for vector in &vectors {
            for row in 0..=vector.len() {
                let expected = HashKey::from_datum(&vector.get(row).unwrap_or(Datum::Null));
                let actual = HashKey::from_vector(vector, row);
                assert_eq!(actual, expected, "row {row} of {vector:?}");
            }
        }
    }
}
