//! Planner support function stubs.
//!
//! PostgreSQL exposes planner/support helper functions as real SQL-callable
//! functions with signature `(internal) -> internal`. This project does not
//! implement the full planner support-function protocol, but registers these
//! names with the correct signature so catalog lookups and direct calls do not
//! fail.

use rusty_types::datum::Datum;
const OID_INTERNAL: u32 = 2281;

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::Registry;

fn support_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn scalar(
    registry: &mut Registry,
    name: &'static str,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        &[OID_INTERNAL],
        OID_INTERNAL,
        FunctionKind::Scalar,
        Volatility::Immutable,
        false,
        Implementation::Scalar(support_stub),
    )?;
    Ok(())
}

/// Registers planner support function names.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for name in [
        "array_append_support",
        "array_prepend_support",
        "array_unnest_support",
        "elem_contained_by_range_support",
        "generate_series_int4_support",
        "generate_series_int8_support",
        "generate_series_numeric_support",
        "generate_series_timestamp_support",
        "int8inc_support",
        "interval_support",
        "network_subset_support",
        "numeric_support",
        "text_starts_with_support",
        "texticlike_support",
        "texticregexeq_support",
        "textlike_support",
        "textregexeq_support",
        "time_support",
        "timestamp_support",
        "varbit_support",
        "varchar_support",
        "window_cume_dist_support",
        "window_dense_rank_support",
        "window_ntile_support",
        "window_percent_rank_support",
        "window_rank_support",
        "window_row_number_support",
    ] {
        scalar(registry, name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const OID_INTERNAL: u32 = 2281;

    #[test]
    fn support_functions_are_registered() {
        let registry = Registry::bootstrap();
        for name in [
            "array_append_support",
            "array_prepend_support",
            "array_unnest_support",
            "elem_contained_by_range_support",
            "generate_series_int4_support",
            "generate_series_int8_support",
            "generate_series_numeric_support",
            "generate_series_timestamp_support",
            "int8inc_support",
            "interval_support",
            "network_subset_support",
            "numeric_support",
            "text_starts_with_support",
            "texticlike_support",
            "texticregexeq_support",
            "textlike_support",
            "textregexeq_support",
            "time_support",
            "timestamp_support",
            "varbit_support",
            "varchar_support",
            "window_cume_dist_support",
            "window_dense_rank_support",
            "window_ntile_support",
            "window_percent_rank_support",
            "window_rank_support",
            "window_row_number_support",
        ] {
            let def = registry
                .lookup(name, &[OID_INTERNAL])
                .unwrap_or_else(|e| panic!("{name} not found: {e}"));
            assert_eq!(def.ret, OID_INTERNAL);
            let out = match &def.implementation {
                Implementation::Scalar(f) => f(&[Datum::Null]).unwrap(),
                _ => panic!("{name} not scalar"),
            };
            assert_eq!(out, Datum::Null);
        }
    }
}
