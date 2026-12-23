//! Resolution of PL/pgSQL function calls that are not built-in functions.

use rusty_types::datum::Datum;

use crate::error::PlpgsqlError;
use crate::exec::{CallResult, ParamDef};
use crate::spi::Spi;

/// A resolved function: its name, input types, result type and output
/// parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionSignature {
    /// Function name as written at the call site.
    pub name: String,
    /// Input argument type OIDs, covering `IN` and `INOUT` parameters.
    pub arg_types: Vec<u32>,
    /// Parameter names aligned with `arg_types`, used for named notation.
    pub arg_names: Vec<String>,
    /// Default expressions aligned with `arg_types`, as SQL text.
    pub arg_defaults: Vec<Option<String>>,
    /// Result type OID, or the element type for a set-returning function.
    pub return_type: u32,
    /// Whether the function returns a set.
    pub returns_set: bool,
    /// `OUT` and `INOUT` parameters, in declaration order.
    pub out_params: Vec<ParamDef>,
    /// Whether the routine is a procedure invoked with `CALL`.
    pub is_procedure: bool,
}

impl FunctionSignature {
    /// Creates a scalar function signature.
    #[must_use]
    pub fn new(name: impl Into<String>, arg_types: Vec<u32>, return_type: u32) -> Self {
        Self {
            name: name.into(),
            arg_types,
            arg_names: Vec::new(),
            arg_defaults: Vec::new(),
            return_type,
            returns_set: false,
            out_params: Vec::new(),
            is_procedure: false,
        }
    }

    /// Marks the function as set-returning.
    #[must_use]
    pub fn with_setof(mut self) -> Self {
        self.returns_set = true;
        self
    }

    /// Attaches `OUT`/`INOUT` parameters.
    #[must_use]
    pub fn with_out_params(mut self, out_params: Vec<ParamDef>) -> Self {
        self.out_params = out_params;
        self
    }

    /// Sets the parameter names used by named notation.
    #[must_use]
    pub fn with_arg_names(mut self, arg_names: Vec<String>) -> Self {
        self.arg_names = arg_names;
        self
    }

    /// Sets the default expressions aligned with the input argument types.
    #[must_use]
    pub fn with_arg_defaults(mut self, arg_defaults: Vec<Option<String>>) -> Self {
        self.arg_defaults = arg_defaults;
        self
    }

    /// Marks the signature as a procedure.
    #[must_use]
    pub fn with_procedure(mut self) -> Self {
        self.is_procedure = true;
        self
    }

    /// Returns the number of output parameters.
    #[must_use]
    pub fn out_count(&self) -> usize {
        self.out_params.len()
    }
}

/// Resolves and executes PL/pgSQL function calls made from expressions.
///
/// The interpreter first tries the built-in [`rusty_funcs`] registry. When no
/// built-in matches, it asks the resolver for a signature and, if one is
/// found, calls it. Implementations usually own the compiled
/// [`crate::PlpgsqlFunction`]s of a schema.
pub trait FunctionResolver {
    /// Looks a function up by name and actual argument type OIDs.
    ///
    /// Returning `None` makes the interpreter report `42883`
    /// (`undefined_function`).
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature>;

    /// Runs a resolved function with already-coerced arguments.
    ///
    /// # Errors
    ///
    /// Returns the error raised by the called function.
    fn call(
        &mut self,
        signature: FunctionSignature,
        args: &[Datum],
        spi: &mut dyn Spi,
    ) -> Result<CallResult, PlpgsqlError>;
}
