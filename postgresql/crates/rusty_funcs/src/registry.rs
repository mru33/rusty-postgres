//! The function registry: registration, lookup and implicit-cast resolution.

use std::collections::HashMap;

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_CIDR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT8, OID_JSON,
    OID_JSONB, OID_MACADDR, OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_REGCLASS,
    OID_REGCOLLATION, OID_REGCONFIG, OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER,
    OID_REGOPERATOR, OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT,
    OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TSQUERY, OID_TSVECTOR, OID_UUID, OID_XML,
};

use crate::aggregate::AggregateKind;
use crate::cast::cast;
use crate::error::FuncError;
use crate::function::{FunctionDef, FunctionKind, Implementation, ScalarFn, Volatility};

/// A pseudo type OID matching any argument type, PostgreSQL's `any` (2276).
pub const OID_ANY: u32 = 2276;

/// The first OID assigned to a built-in function by [`Registry::bootstrap`].
pub const FIRST_BUILTIN_FUNCTION_OID: u32 = 10_000;

/// An in-memory `pg_proc` image with name-and-argument lookup.
#[derive(Clone, Debug)]
pub struct Registry {
    functions: Vec<FunctionDef>,
    by_oid: HashMap<u32, usize>,
    next_oid: u32,
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            functions: Vec::new(),
            by_oid: HashMap::new(),
            next_oid: FIRST_BUILTIN_FUNCTION_OID,
        }
    }

    /// Creates a registry populated with every built-in function and
    /// aggregate.
    ///
    /// # Panics
    ///
    /// Panics if the built-in table contains a duplicate signature, which
    /// would be a bug in this crate.
    pub fn bootstrap() -> Self {
        let mut registry = Self::new();
        crate::builtins::register_all(&mut registry).expect("built-in function table is valid");
        registry
    }

    /// Registers a function definition.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::InvalidArgument`] when the OID or the
    /// name-and-argument signature is already registered.
    pub fn register(&mut self, def: FunctionDef) -> Result<(), FuncError> {
        if self.by_oid.contains_key(&def.oid) {
            return Err(FuncError::InvalidArgument(format!(
                "function OID {} is already registered",
                def.oid
            )));
        }
        if self
            .functions
            .iter()
            .any(|existing| existing.name == def.name && existing.args == def.args)
        {
            return Err(FuncError::InvalidArgument(format!(
                "function {} already exists with the same argument types",
                def.name
            )));
        }
        self.by_oid.insert(def.oid, self.functions.len());
        self.functions.push(def);
        Ok(())
    }

    /// Registers a built-in, assigning it the next free OID.
    ///
    /// OIDs are assigned in registration order starting at
    /// [`FIRST_BUILTIN_FUNCTION_OID`], so they are stable for a given build of
    /// this crate.
    ///
    /// # Errors
    ///
    /// Returns an error if the signature is already registered or the OID
    /// space is exhausted.
    // One field per `pg_proc` column: the call sites read better than a
    // builder or a half-filled `FunctionDef` with a placeholder OID.
    #[allow(clippy::too_many_arguments)]
    pub fn register_builtin(
        &mut self,
        name: &'static str,
        args: &'static [u32],
        ret: u32,
        kind: FunctionKind,
        volatility: Volatility,
        strict: bool,
        implementation: Implementation,
    ) -> Result<u32, FuncError> {
        let oid = self.next_oid;
        self.next_oid = oid
            .checked_add(1)
            .ok_or_else(|| FuncError::InvalidArgument("function OID space exhausted".into()))?;
        self.register(FunctionDef {
            oid,
            name,
            args,
            ret,
            kind,
            volatility,
            strict,
            implementation,
        })?;
        Ok(oid)
    }

    /// Returns the number of registered functions.
    pub fn len(&self) -> usize {
        self.functions.len()
    }

    /// Returns `true` when no function is registered.
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
    }

    /// Iterates over the registered definitions in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &FunctionDef> {
        self.functions.iter()
    }

    /// Looks a function up by OID.
    pub fn get_by_oid(&self, oid: u32) -> Option<&FunctionDef> {
        self.by_oid.get(&oid).map(|index| &self.functions[*index])
    }

    /// Looks a function up by name and argument type OIDs.
    ///
    /// Resolution prefers an exact signature match, then the cheapest chain
    /// of implicit casts (integer widening, numeric conversion and finally
    /// conversion to `text`). Ties are broken in registration order.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::UndefinedFunction`] when nothing matches.
    pub fn lookup(&self, name: &str, args: &[u32]) -> Result<&FunctionDef, FuncError> {
        self.resolve(name, args, None).map(|(def, _)| def)
    }

    /// Calls a scalar function by name, applying implicit casts to the
    /// selected signature.
    ///
    /// A strict function called with a `NULL` argument returns `NULL` without
    /// running its implementation.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::UndefinedFunction`] when no signature matches,
    /// [`FuncError::UndefinedCast`] when an argument cannot be converted, or
    /// any error raised by the implementation. Aggregates and window
    /// functions cannot be called this way and return
    /// [`FuncError::Unsupported`].
    pub fn call(&self, name: &str, args: &[Datum]) -> Result<Datum, FuncError> {
        let arg_oids: Vec<u32> = args.iter().map(Datum::type_oid).collect();
        let array_placeholders: Vec<bool> = args
            .iter()
            .map(|arg| {
                arg.type_oid() == rusty_types::oid::OID_INVALID && matches!(arg, Datum::Array(_))
            })
            .collect();
        let (def, targets) = self.resolve(name, &arg_oids, Some(&array_placeholders))?;
        match def.kind {
            FunctionKind::Aggregate => {
                return Err(FuncError::Unsupported(format!(
                    "aggregate function {} cannot be called as a scalar",
                    def.name
                )));
            }
            FunctionKind::Window => {
                return Err(FuncError::Unsupported(format!(
                    "window function {} is not supported",
                    def.name
                )));
            }
            FunctionKind::Scalar => {}
        }
        if def.strict && args.iter().any(|arg| matches!(arg, Datum::Null)) {
            return Ok(Datum::Null);
        }
        let mut cast_args = Vec::with_capacity(args.len());
        for (value, target) in args.iter().zip(&targets) {
            cast_args.push(cast(value, *target)?);
        }
        match def.implementation {
            Implementation::Scalar(function) => function(&cast_args),
            Implementation::Aggregate(_) | Implementation::Window(_) => {
                Err(FuncError::Unsupported(format!(
                    "function {} has no scalar implementation",
                    def.name
                )))
            }
        }
    }

    /// Looks up an aggregate by name and argument type OIDs.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::UndefinedFunction`] when nothing matches and
    /// [`FuncError::InvalidArgument`] when the match is not an aggregate.
    pub fn aggregate_kind(&self, name: &str, args: &[u32]) -> Result<AggregateKind, FuncError> {
        let def = self.lookup(name, args)?;
        match def.implementation {
            Implementation::Aggregate(kind) => Ok(kind),
            Implementation::Scalar(_) | Implementation::Window(_) => Err(
                FuncError::InvalidArgument(format!("{} is not an aggregate function", def.name)),
            ),
        }
    }

    /// Resolves a call to a definition plus the target type OID of each
    /// argument.
    ///
    /// When `array_placeholders` marks an argument as an empty or all-NULL
    /// array, the `any` pseudo-type is preferred over concrete signatures so
    /// generic array operators win over unrelated range or geometry overloads.
    fn resolve(
        &self,
        name: &str,
        args: &[u32],
        array_placeholders: Option<&[bool]>,
    ) -> Result<(&FunctionDef, Vec<u32>), FuncError> {
        let mut best: Option<(&FunctionDef, Vec<u32>, i32)> = None;
        for def in &self.functions {
            if def.name != name {
                continue;
            }
            let Some(targets) = match_arguments(def.args, args) else {
                continue;
            };
            let mut cost = 0i32;
            let mut assignable = true;
            for (index, (actual, target)) in args.iter().zip(&targets).enumerate() {
                if array_placeholders.is_some_and(|mask| mask.get(index) == Some(&true)) {
                    cost += if *target == OID_ANY { 0 } else { 1 };
                    continue;
                }
                match cast_cost(*actual, *target) {
                    Some(arg_cost) => cost += arg_cost,
                    None => {
                        assignable = false;
                        break;
                    }
                }
            }
            if !assignable {
                continue;
            }
            // Prefer an exact argument count over a variadic match.
            if def.args.last() == Some(&OID_ANY) && args.len() > def.args.len() {
                cost += i32::try_from(args.len() - def.args.len()).unwrap_or(i32::MAX);
            }
            if best
                .as_ref()
                .is_none_or(|(_, _, best_cost)| cost < *best_cost)
            {
                best = Some((def, targets, cost));
            }
        }
        match best {
            Some((def, targets, _)) => Ok((def, targets)),
            None => Err(FuncError::UndefinedFunction {
                name: name.to_owned(),
                args: args.to_vec(),
            }),
        }
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// Matches actual argument OIDs against a declared parameter list.
///
/// Returns the target type of each actual argument. A trailing
/// [`OID_ANY`] parameter is variadic: it absorbs every remaining argument.
fn match_arguments(declared: &[u32], actual: &[u32]) -> Option<Vec<u32>> {
    let variadic = declared.last() == Some(&OID_ANY);
    if variadic {
        if actual.len() + 1 < declared.len() {
            return None;
        }
    } else if declared.len() != actual.len() {
        return None;
    }
    Some(
        actual
            .iter()
            .enumerate()
            .map(|(index, _)| declared[index.min(declared.len() - 1)])
            .collect(),
    )
}

/// The implicit-cast cost from `source` to `target`, or `None` when no
/// implicit cast exists.
///
/// Cost 0 is an exact match. Lower costs win: integer widening is cheapest,
/// then conversion through `numeric`, then floating point. The `any` pseudo
/// type costs more than a real conversion but less than the `text` fallback,
/// so an exact signature always wins. An untyped `NULL` argument
/// (`OID_INVALID`) matches anything for free.
pub(crate) fn cast_cost(source: u32, target: u32) -> Option<i32> {
    if source == target || source == rusty_types::oid::OID_INVALID {
        return Some(0);
    }
    if target == OID_ANY {
        return Some(8);
    }
    let cost = match (source, target) {
        // Pseudotype/cstring compatibility: represented as text in this engine.
        (OID_TEXT, rusty_types::oid::OID_CSTRING) => 1,
        (rusty_types::oid::OID_CSTRING, OID_TEXT) => 1,
        (OID_TEXT, rusty_types::oid::OID_UNKNOWN) => 1,
        (rusty_types::oid::OID_UNKNOWN, OID_TEXT) => 1,
        (OID_TEXT, rusty_types::oid::OID_VOID) => 1,
        (rusty_types::oid::OID_VOID, OID_TEXT) => 1,
        (OID_TEXT, rusty_types::oid::OID_INTERNAL) => 1,
        (OID_TEXT, rusty_types::oid::OID_TRIGGER) => 1,
        (OID_TEXT, rusty_types::oid::OID_EVENT_TRIGGER) => 1,
        (OID_TEXT, rusty_types::oid::OID_LANGUAGE_HANDLER) => 1,
        (OID_TEXT, rusty_types::oid::OID_FDW_HANDLER) => 1,
        (OID_TEXT, rusty_types::oid::OID_INDEX_AM_HANDLER) => 1,
        (OID_TEXT, rusty_types::oid::OID_TABLE_AM_HANDLER) => 1,
        (OID_TEXT, rusty_types::oid::OID_TSM_HANDLER) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_DDL_COMMAND) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_NODE_TREE) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_NDISTINCT) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_DEPENDENCIES) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_MCV_LIST) => 1,
        (OID_TEXT, rusty_types::oid::OID_PG_SNAPSHOT) => 1,
        (OID_TEXT, rusty_types::oid::OID_TXID_SNAPSHOT) => 1,
        (rusty_types::oid::OID_PG_DDL_COMMAND, OID_TEXT) => 1,
        (rusty_types::oid::OID_PG_NODE_TREE, OID_TEXT) => 1,
        (rusty_types::oid::OID_PG_NDISTINCT, OID_TEXT) => 1,
        (rusty_types::oid::OID_PG_DEPENDENCIES, OID_TEXT) => 1,
        (rusty_types::oid::OID_PG_MCV_LIST, OID_TEXT) => 1,
        (rusty_types::oid::OID_PG_SNAPSHOT, OID_TEXT) => 1,
        (rusty_types::oid::OID_TXID_SNAPSHOT, OID_TEXT) => 1,
        (OID_INT2, OID_INT4) => 1,
        (OID_INT2, OID_OID) => 1,
        (OID_INT4, OID_OID) => 1,
        (OID_INT8, OID_OID) => 2,
        (OID_TEXT, rusty_types::oid::OID_PG_LSN) => 6,
        (OID_TEXT, rusty_types::oid::OID_XID8) => 6,
        (OID_INT2, OID_INT8) => 2,
        (OID_INT2, OID_NUMERIC) => 3,
        (OID_INT2, OID_FLOAT4) => 4,
        (OID_INT2, OID_FLOAT8) => 5,
        (OID_INT4, OID_INT8) => 1,
        (OID_INT4, OID_NUMERIC) => 2,
        (OID_INT4, OID_FLOAT8) => 3,
        (OID_INT4, OID_FLOAT4) => 4,
        (OID_INT8, OID_NUMERIC) => 1,
        (OID_INT8, OID_FLOAT8) => 2,
        (OID_INT8, OID_FLOAT4) => 3,
        (OID_NUMERIC, OID_FLOAT8) => 1,
        (OID_NUMERIC, OID_FLOAT4) => 2,
        (OID_FLOAT4, OID_FLOAT8) => 1,
        (OID_DATE, OID_TIMESTAMP) => 1,
        (OID_DATE, OID_TIMESTAMPTZ) => 2,
        (OID_TIMESTAMP, OID_TIMESTAMPTZ) => 1,
        (OID_JSON, OID_JSONB) => 1,
        (OID_JSONB, OID_JSON) => 1,
        (OID_TEXT, OID_JSON) => 6,
        (OID_TEXT, OID_JSONB) => 6,
        (OID_TEXT, crate::oid_names::OID_TEXT_ARRAY) => 5,
        (OID_TEXT, OID_UUID) => 6,
        (OID_TEXT, OID_INET) => 6,
        (OID_TEXT, OID_CIDR) => 6,
        (OID_TEXT, OID_MACADDR) => 6,
        (OID_TEXT, OID_MONEY) => 6,
        (OID_TEXT, OID_NAME) => 5,
        (OID_TEXT, OID_OID) => 8,
        (OID_TEXT, OID_REGCLASS) => 6,
        (OID_TEXT, rusty_types::oid::OID_BPCHAR) => 5,
        (OID_TEXT, rusty_types::oid::OID_CHAR) => 5,
        (OID_TEXT, OID_TSVECTOR) => 6,
        (OID_TEXT, OID_TSQUERY) => 6,
        (OID_TEXT, OID_XML) => 6,
        (
            OID_OID,
            OID_REGPROCEDURE
            | OID_REGOPER
            | OID_REGOPERATOR
            | OID_REGCONFIG
            | OID_REGDICTIONARY
            | OID_REGCOLLATION,
        ) => 1,
        (
            OID_TEXT,
            OID_REGPROCEDURE
            | OID_REGOPER
            | OID_REGOPERATOR
            | OID_REGCONFIG
            | OID_REGDICTIONARY
            | OID_REGCOLLATION,
        ) => 6,
        (
            OID_OID,
            OID_REGCLASS
            | OID_REGTYPE
            | OID_REGPROC
            | OID_REGNAMESPACE
            | OID_REGROLE,
        ) => 1,
        (OID_INT2, OID_MONEY) | (OID_INT4, OID_MONEY) | (OID_INT8, OID_MONEY) => 6,
        (OID_NUMERIC, OID_MONEY) | (OID_FLOAT8, OID_MONEY) => 6,
        (OID_INET, OID_CIDR) => 1,
        (OID_CIDR, OID_INET) => 1,
        (_, OID_TEXT) => 10,
        _ => return None,
    };
    Some(cost)
}

/// Convenience wrapper used by the built-in tables.
pub(crate) fn scalar(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    strict: bool,
    function: ScalarFn,
) -> Result<u32, FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        Volatility::Immutable,
        strict,
        Implementation::Scalar(function),
    )
}
