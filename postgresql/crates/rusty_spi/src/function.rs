//! [`FunctionCaller`]: compile and invoke PL/pgSQL functions over a session.

use std::path::Path;

use rusty_plpgsql::{CallResult, PlpgsqlFunction};
use rusty_types::datum::Datum;

use crate::error::SpiBridgeError;
use crate::session::SpiSession;

/// Compiles PL/pgSQL functions and runs them against one [`SpiSession`].
///
/// The caller owns the session, so several functions can run in sequence
/// against the same transaction and see each other's SQL effects.
pub struct FunctionCaller {
    session: SpiSession,
}

impl FunctionCaller {
    /// Wraps an existing session.
    #[must_use]
    pub fn new(session: SpiSession) -> Self {
        Self { session }
    }

    /// Opens a session under `data_dir` and wraps it.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the session cannot be opened.
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, SpiBridgeError> {
        Ok(Self::new(SpiSession::new(data_dir.as_ref().to_path_buf())?))
    }

    /// Returns the underlying session.
    #[must_use]
    pub fn session(&self) -> &SpiSession {
        &self.session
    }

    /// Returns the underlying session mutably.
    pub fn session_mut(&mut self) -> &mut SpiSession {
        &mut self.session
    }

    /// Consumes the caller and returns the session.
    #[must_use]
    pub fn into_session(self) -> SpiSession {
        self.session
    }

    /// Registers a compiled function so SQL `SELECT name(...)` inside another
    /// function can invoke it.
    pub fn register(&mut self, name: &str, function: PlpgsqlFunction) {
        self.session.register_function(name, function);
    }

    /// Compiles a function body.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] with SQLSTATE `42601` when the body cannot
    /// be parsed.
    pub fn compile(
        &self,
        source: &str,
        param_types: &[u32],
        return_type: u32,
    ) -> Result<PlpgsqlFunction, SpiBridgeError> {
        PlpgsqlFunction::compile(source, param_types, return_type).map_err(SpiBridgeError::from)
    }

    /// Invokes a compiled function with `args`.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when the argument count or types are wrong
    /// or a statement inside the function fails.
    pub fn call(
        &mut self,
        function: &mut PlpgsqlFunction,
        args: &[Datum],
    ) -> Result<CallResult, SpiBridgeError> {
        function
            .call(args, &mut self.session)
            .map_err(SpiBridgeError::from)
    }

    /// Compiles and invokes a function in one step.
    ///
    /// # Errors
    ///
    /// Returns a [`SpiBridgeError`] when compilation or execution fails.
    pub fn call_source(
        &mut self,
        source: &str,
        param_types: &[u32],
        return_type: u32,
        args: &[Datum],
    ) -> Result<CallResult, SpiBridgeError> {
        let mut function = self.compile(source, param_types, return_type)?;
        self.call(&mut function, args)
    }
}
