//! Registration of the complete built-in function table.

use rusty_types::oid::{OID_FLOAT8, OID_INT4, OID_INT8};

use crate::advisory;
use crate::aggregate;
use crate::arithmetic;
use crate::array;
use crate::bitstring;
use crate::brin;
use crate::btree;
use crate::catalog;
use crate::compare;
use crate::in_range;
use crate::datetime;
use crate::encoding;
use crate::error::FuncError;
use crate::file_funcs;
use crate::function::{FunctionKind, Implementation, Volatility, WindowKind};
use crate::geometry;
use crate::hash;
use crate::hooks;
use crate::introspection;
use crate::json_record;
use crate::jsonb;
use crate::jsonpath;
use crate::keywords;
use crate::large_object;
use crate::math;
use crate::misc;
use crate::money;
use crate::network;
use crate::pattern;
use crate::privilege;
use crate::range;
use crate::replication;
use crate::registry::{OID_ANY, Registry};
use crate::session;
use crate::size;
use crate::stat_funcs;
use crate::text;
use crate::textsearch;
use crate::type_casts;
use crate::typeinfo;
use crate::typeio_binary;
use crate::typeio_funcs;
use crate::uuid;
use crate::wal;
use crate::xml;

/// Registers every built-in scalar, aggregate and window function.
pub(crate) fn register_all(registry: &mut Registry) -> Result<(), FuncError> {
    arithmetic::register(registry)?;
    text::register(registry)?;
    encoding::register(registry)?;
    file_funcs::register(registry)?;
    pattern::register(registry)?;
    compare::register(registry)?;
    in_range::register(registry)?;
    btree::register(registry)?;
    brin::register(registry)?;
    crate::index_support::register(registry)?;
    datetime::register(registry)?;
    math::register(registry)?;
    catalog::register(registry)?;
    size::register(registry)?;
    range::register(registry)?;
    uuid::register(registry)?;
    network::register(registry)?;
    array::register(registry)?;
    bitstring::register(registry)?;
    jsonb::register(registry)?;
    json_record::register(registry)?;
    jsonpath::register(registry)?;
    textsearch::register(registry)?;
    crate::record::register(registry)?;
    money::register(registry)?;
    xml::register(registry)?;
    typeinfo::register(registry)?;
    type_casts::register(registry)?;
    typeio_binary::register(registry)?;
    typeio_funcs::register(registry)?;
    geometry::register(registry)?;
    hash::register(registry)?;
    hooks::register(registry)?;
    privilege::register(registry)?;
    keywords::register(registry)?;
    misc::register(registry)?;
    crate::pg_catalog_intro::register(registry)?;
    wal::register(registry)?;
    introspection::register(registry)?;
    session::register(registry)?;
    crate::snapshot::register(registry)?;
    advisory::register(registry)?;
    aggregate::register(registry)?;
    crate::aggregate_support::register(registry)?;
    crate::support::register(registry)?;
    register_windows(registry)?;
    crate::sequence::register(registry)?;
    stat_funcs::register(registry)?;
    crate::stat_helpers::register(registry)?;
    large_object::register(registry)?;
    crate::trigger_funcs::register(registry)?;
    replication::register(registry)?;
    crate::catalog_extras::register(registry)?;
    crate::origin::register(registry)?;
    crate::remaining_support::register(registry)?;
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
    for (name, kind) in [
        ("percent_rank", WindowKind::PercentRank),
        ("cume_dist", WindowKind::CumeDist),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_FLOAT8,
            FunctionKind::Window,
            Volatility::Immutable,
            true,
            Implementation::Window(kind),
        )?;
    }
    registry.register_builtin(
        "ntile",
        &[OID_INT4],
        OID_INT4,
        FunctionKind::Window,
        Volatility::Immutable,
        true,
        Implementation::Window(WindowKind::Ntile),
    )?;
    for (name, kind) in [("lag", WindowKind::Lag), ("lead", WindowKind::Lead)] {
        for args in [
            &[OID_ANY][..],
            &[OID_ANY, OID_INT4],
            &[OID_ANY, OID_INT4, OID_ANY],
        ] {
            registry.register_builtin(
                name,
                args,
                OID_ANY,
                FunctionKind::Window,
                Volatility::Immutable,
                true,
                Implementation::Window(kind),
            )?;
        }
    }
    for (name, kind) in [
        ("first_value", WindowKind::FirstValue),
        ("last_value", WindowKind::LastValue),
    ] {
        registry.register_builtin(
            name,
            &[OID_ANY],
            OID_ANY,
            FunctionKind::Window,
            Volatility::Immutable,
            true,
            Implementation::Window(kind),
        )?;
    }
    registry.register_builtin(
        "nth_value",
        &[OID_ANY, OID_INT4],
        OID_ANY,
        FunctionKind::Window,
        Volatility::Immutable,
        true,
        Implementation::Window(WindowKind::NthValue),
    )?;
    Ok(())
}
