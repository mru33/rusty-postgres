//! Registration of the complete built-in function table.

use rusty_types::oid::OID_INT8;

use crate::aggregate;
use crate::arithmetic;
use crate::compare;
use crate::datetime;
use crate::encoding;
use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility, WindowKind};
use crate::jsonb;
use crate::pattern;
use crate::registry::Registry;
use crate::text;

/// Registers every built-in scalar, aggregate and window function.
pub(crate) fn register_all(registry: &mut Registry) -> Result<(), FuncError> {
    arithmetic::register(registry)?;
    text::register(registry)?;
    encoding::register(registry)?;
    pattern::register(registry)?;
    compare::register(registry)?;
    datetime::register(registry)?;
    jsonb::register(registry)?;
    aggregate::register(registry)?;
    register_windows(registry)?;
    Ok(())
}

/// Registers the window function stubs.
fn register_windows(registry: &mut Registry) -> Result<(), FuncError> {
    for (name, kind) in [
        ("row_number", WindowKind::RowNumber),
        ("rank", WindowKind::Rank),
        ("dense_rank", WindowKind::DenseRank),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_INT8,
            FunctionKind::Window,
            Volatility::Immutable,
            true,
            Implementation::Window(kind),
        )?;
    }
    Ok(())
}
