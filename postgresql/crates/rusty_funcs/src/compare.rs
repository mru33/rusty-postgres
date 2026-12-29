//! Comparison and boolean functions over the core datum types.

use std::cmp::Ordering;

use std::net::IpAddr;

use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::network::{Cidr, Inet};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_CHAR, OID_CID, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSONB, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PG_LSN, OID_TEXT, OID_TID,
    OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_XID, OID_XID8,
};
use rusty_types::range::RangeDatum;
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::{TsVector, Weight};

use crate::error::FuncError;
use crate::function::ScalarFn;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers `eq`, `ne`, `lt`, `le`, `gt`, `ge` and the boolean operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let any_pair = &[OID_ANY, OID_ANY];
    scalar(registry, "eq", any_pair, OID_BOOL, true, eq)?;
    scalar(registry, "ne", any_pair, OID_BOOL, true, ne)?;
    scalar(registry, "lt", any_pair, OID_BOOL, true, lt)?;
    scalar(registry, "le", any_pair, OID_BOOL, true, le)?;
    scalar(registry, "gt", any_pair, OID_BOOL, true, gt)?;
    scalar(registry, "ge", any_pair, OID_BOOL, true, ge)?;
    scalar(registry, "=", any_pair, OID_BOOL, true, eq)?;
    scalar(registry, "<>", any_pair, OID_BOOL, true, ne)?;
    scalar(registry, "<", any_pair, OID_BOOL, true, lt)?;
    scalar(registry, "<=", any_pair, OID_BOOL, true, le)?;
    scalar(registry, ">", any_pair, OID_BOOL, true, gt)?;
    scalar(registry, ">=", any_pair, OID_BOOL, true, ge)?;
    scalar(registry, "not", &[OID_BOOL], OID_BOOL, true, not)?;
    scalar(
        registry,
        "and",
        &[OID_BOOL, OID_BOOL],
        OID_BOOL,
        false,
        bool_and,
    )?;
    scalar(
        registry,
        "or",
        &[OID_BOOL, OID_BOOL],
        OID_BOOL,
        false,
        bool_or,
    )?;
    register_concrete_comparisons(registry)?;
    register_constructors(registry)?;
    register_in_range(registry)?;
    Ok(())
}

/// Registers the concrete comparison functions for numeric, boolean and
/// identity-like types.
fn register_concrete_comparisons(registry: &mut Registry) -> Result<(), FuncError> {
    register_predicates(
        registry,
        &[OID_INT2, OID_INT2],
        &[
            ("int2eq", eq),
            ("int2ne", ne),
            ("int2lt", lt),
            ("int2le", le),
            ("int2gt", gt),
            ("int2ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_INT2, OID_INT2],
        OID_INT2,
        None,
        None,
        None,
    )?;
    register_predicates(
        registry,
        &[OID_INT4, OID_INT4],
        &[
            ("int4eq", eq),
            ("int4ne", ne),
            ("int4lt", lt),
            ("int4le", le),
            ("int4gt", gt),
            ("int4ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_INT4, OID_INT4],
        OID_INT4,
        None,
        None,
        None,
    )?;
    register_predicates(
        registry,
        &[OID_INT8, OID_INT8],
        &[
            ("int8eq", eq),
            ("int8ne", ne),
            ("int8lt", lt),
            ("int8le", le),
            ("int8gt", gt),
            ("int8ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_INT8, OID_INT8],
        OID_INT8,
        None,
        None,
        None,
    )?;
    register_predicates(
        registry,
        &[OID_FLOAT4, OID_FLOAT4],
        &[
            ("float4eq", eq),
            ("float4ne", ne),
            ("float4lt", lt),
            ("float4le", le),
            ("float4gt", gt),
            ("float4ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_FLOAT4, OID_FLOAT4],
        OID_FLOAT4,
        None,
        None,
        None,
    )?;
    register_predicates(
        registry,
        &[OID_FLOAT8, OID_FLOAT8],
        &[
            ("float8eq", eq),
            ("float8ne", ne),
            ("float8lt", lt),
            ("float8le", le),
            ("float8gt", gt),
            ("float8ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        None,
        None,
        None,
    )?;
    for (args, names) in [
        (
            &[OID_INT2, OID_INT4][..],
            [
                "int24eq", "int24ne", "int24lt", "int24le", "int24gt", "int24ge",
            ],
        ),
        (
            &[OID_INT4, OID_INT2][..],
            [
                "int42eq", "int42ne", "int42lt", "int42le", "int42gt", "int42ge",
            ],
        ),
        (
            &[OID_INT2, OID_INT8][..],
            [
                "int28eq", "int28ne", "int28lt", "int28le", "int28gt", "int28ge",
            ],
        ),
        (
            &[OID_INT8, OID_INT2][..],
            [
                "int82eq", "int82ne", "int82lt", "int82le", "int82gt", "int82ge",
            ],
        ),
        (
            &[OID_INT4, OID_INT8][..],
            [
                "int48eq", "int48ne", "int48lt", "int48le", "int48gt", "int48ge",
            ],
        ),
        (
            &[OID_INT8, OID_INT4][..],
            [
                "int84eq", "int84ne", "int84lt", "int84le", "int84gt", "int84ge",
            ],
        ),
        (
            &[OID_FLOAT4, OID_FLOAT8][..],
            [
                "float48eq",
                "float48ne",
                "float48lt",
                "float48le",
                "float48gt",
                "float48ge",
            ],
        ),
        (
            &[OID_FLOAT8, OID_FLOAT4][..],
            [
                "float84eq",
                "float84ne",
                "float84lt",
                "float84le",
                "float84gt",
                "float84ge",
            ],
        ),
    ] {
        register_predicates(
            registry,
            args,
            &[
                (names[0], eq),
                (names[1], ne),
                (names[2], lt),
                (names[3], le),
                (names[4], gt),
                (names[5], ge),
            ],
        )?;
    }

    register_predicates(
        registry,
        &[OID_BOOL, OID_BOOL],
        &[
            ("booleq", eq),
            ("boolne", ne),
            ("boollt", lt),
            ("boolle", le),
            ("boolgt", gt),
            ("boolge", ge),
        ],
    )?;
    register_predicates(
        registry,
        &[OID_OID, OID_OID],
        &[
            ("oideq", eq),
            ("oidne", ne),
            ("oidlt", lt),
            ("oidle", le),
            ("oidgt", gt),
            ("oidge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_OID, OID_OID],
        OID_OID,
        None,
        Some("oidlarger"),
        Some("oidsmaller"),
    )?;
    register_predicates(
        registry,
        &[OID_TID, OID_TID],
        &[
            ("tideq", eq),
            ("tidne", ne),
            ("tidlt", lt),
            ("tidle", le),
            ("tidgt", gt),
            ("tidge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_TID, OID_TID],
        OID_TID,
        None,
        Some("tidlarger"),
        Some("tidsmaller"),
    )?;
    register_predicates(registry, &[OID_CID, OID_CID], &[("cideq", eq)])?;
    register_predicates(
        registry,
        &[OID_XID, OID_XID],
        &[("xideq", eq), ("xidneq", ne)],
    )?;
    register_predicates(
        registry,
        &[OID_XID, OID_INT4],
        &[("xideqint4", xideqint4), ("xidneqint4", xidneqint4)],
    )?;
    register_predicates(
        registry,
        &[OID_OIDVECTOR, OID_OIDVECTOR],
        &[
            ("oidvectoreq", oidvectoreq),
            ("oidvectorne", oidvectorne),
            ("oidvectorlt", oidvectorlt),
            ("oidvectorle", oidvectorle),
            ("oidvectorgt", oidvectorgt),
            ("oidvectorge", oidvectorge),
        ],
    )?;
    register_predicates(
        registry,
        &[OID_XID8, OID_XID8],
        &[
            ("xid8eq", eq),
            ("xid8ne", ne),
            ("xid8lt", lt),
            ("xid8le", le),
            ("xid8gt", gt),
            ("xid8ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_XID8, OID_XID8],
        OID_XID8,
        Some("xid8cmp"),
        Some("xid8_larger"),
        Some("xid8_smaller"),
    )?;
    register_predicates(
        registry,
        &[OID_PG_LSN, OID_PG_LSN],
        &[
            ("pg_lsn_eq", eq),
            ("pg_lsn_ne", ne),
            ("pg_lsn_lt", lt),
            ("pg_lsn_le", le),
            ("pg_lsn_gt", gt),
            ("pg_lsn_ge", ge),
        ],
    )?;
    register_ordering(
        registry,
        &[OID_PG_LSN, OID_PG_LSN],
        OID_PG_LSN,
        Some("pg_lsn_cmp"),
        Some("pg_lsn_larger"),
        Some("pg_lsn_smaller"),
    )?;
    register_ordering(
        registry,
        &[OID_ANY, OID_ANY],
        OID_ANY,
        None,
        Some("enum_larger"),
        Some("enum_smaller"),
    )?;
    scalar(
        registry,
        "enum_cmp",
        &[OID_ANY, OID_ANY],
        OID_INT4,
        true,
        enum_cmp,
    )?;
    register_predicates(
        registry,
        &[OID_ANY, OID_ANY],
        &[
            ("enum_eq", enum_eq),
            ("enum_ne", enum_ne),
            ("enum_lt", enum_lt),
            ("enum_le", enum_le),
            ("enum_gt", enum_gt),
            ("enum_ge", enum_ge),
        ],
    )?;
    Ok(())
}

/// Extracts a `xid` argument.
fn xid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Xid(value)) => Ok(value.0),
        other => Err(wrong_type("xid", other)),
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// `xideq(xid, integer)`: compares the 32-bit transaction id bit patterns.
fn xideqint4(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = xid_arg(args, 0)?;
    let value = int4_arg(args, 1)? as u32;
    Ok(Datum::Bool(xid == value))
}

/// `xidneq(xid, integer)`.
fn xidneqint4(args: &[Datum]) -> Result<Datum, FuncError> {
    let xid = xid_arg(args, 0)?;
    let value = int4_arg(args, 1)? as u32;
    Ok(Datum::Bool(xid != value))
}

/// Compares two `oidvector` values the way PostgreSQL's `btoidvectorcmp`
/// does: first by length, then element by element.
fn oidvector_order(args: &[Datum]) -> Result<Ordering, FuncError> {
    let left = match args.first() {
        Some(Datum::OidVector(value)) => value,
        other => return Err(wrong_type("oidvector", other)),
    };
    let right = match args.get(1) {
        Some(Datum::OidVector(value)) => value,
        other => return Err(wrong_type("oidvector", other)),
    };
    Ok(left
        .0
        .len()
        .cmp(&right.0.len())
        .then_with(|| left.0.cmp(&right.0)))
}

/// `oidvectoreq(oidvector, oidvector)`.
fn oidvectoreq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? == Ordering::Equal))
}

/// `oidvectorne(oidvector, oidvector)`.
fn oidvectorne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? != Ordering::Equal))
}

/// `oidvectorlt(oidvector, oidvector)`.
fn oidvectorlt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? == Ordering::Less))
}

/// `oidvectorle(oidvector, oidvector)`.
fn oidvectorle(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? != Ordering::Greater))
}

/// `oidvectorgt(oidvector, oidvector)`.
fn oidvectorgt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? == Ordering::Greater))
}

/// `oidvectorge(oidvector, oidvector)`.
fn oidvectorge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(oidvector_order(args)? != Ordering::Less))
}

/// Registers the cast-like `bool` and `char` constructors.
fn register_constructors(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "bool",
        &[OID_INT4],
        OID_BOOL,
        true,
        bool_from_int4,
    )?;
    scalar(
        registry,
        "bool",
        &[OID_JSONB],
        OID_BOOL,
        true,
        bool_from_jsonb,
    )?;
    scalar(
        registry,
        "char",
        &[OID_INT4],
        OID_CHAR,
        true,
        char_from_int4,
    )?;
    scalar(
        registry,
        "char",
        &[OID_TEXT],
        OID_CHAR,
        true,
        char_from_text,
    )?;
    Ok(())
}

/// Registers a set of boolean predicates sharing one argument signature.
pub(crate) fn register_predicates(
    registry: &mut Registry,
    args: &'static [u32],
    predicates: &[(&'static str, ScalarFn)],
) -> Result<(), FuncError> {
    for (name, function) in predicates {
        scalar(registry, name, args, OID_BOOL, true, *function)?;
    }
    Ok(())
}

/// Registers optional `*_cmp`, `*_larger` and `*_smaller` functions for one
/// concrete type pair.
pub(crate) fn register_ordering(
    registry: &mut Registry,
    args: &'static [u32],
    ret: u32,
    cmp_name: Option<&'static str>,
    larger_name: Option<&'static str>,
    smaller_name: Option<&'static str>,
) -> Result<(), FuncError> {
    if let Some(name) = cmp_name {
        scalar(registry, name, args, OID_INT4, true, cmp)?;
    }
    if let Some(name) = larger_name {
        scalar(registry, name, args, ret, true, larger)?;
    }
    if let Some(name) = smaller_name {
        scalar(registry, name, args, ret, true, smaller)?;
    }
    Ok(())
}

/// Microseconds in one day.
const MICROS_PER_DAY: i128 = 86_400_000_000;

/// Compares two non-null values, mixing numeric types and date/time types.
///
/// Integers compare exactly, integers and `numeric` compare as `numeric`,
/// and anything involving a float compares as `double precision` with
/// PostgreSQL's ordering where `NaN` sorts above every number. `date` and
/// `timestamp` compare as timestamps. Other types compare only with
/// themselves.
///
/// # Errors
///
/// Returns [`FuncError::InvalidArgument`] for values with no common
/// comparison, or for `NULL`.
pub(crate) fn compare_values(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    match (left, right) {
        (Datum::Bool(a), Datum::Bool(b)) => Ok(a.cmp(b)),
        (Datum::Text(a), Datum::Text(b)) => Ok(a.cmp(b)),
        (Datum::Json(a), Datum::Json(b)) | (Datum::Jsonb(a), Datum::Jsonb(b)) => Ok(a.cmp(b)),
        (Datum::Json(a), Datum::Jsonb(b)) | (Datum::Jsonb(a), Datum::Json(b)) => Ok(a.cmp(b)),
        (Datum::Bytea(a), Datum::Bytea(b)) => Ok(a.cmp(b)),
        (Datum::Interval(a), Datum::Interval(b)) => Ok(compare_intervals(a, b)),
        (Datum::Time(a), Datum::Time(b)) => Ok(a.cmp(b)),
        (Datum::TimeTz(a), Datum::TimeTz(b)) => Ok(a.cmp(b)),
        (Datum::Bit(a), Datum::Bit(b))
        | (Datum::VarBit(a), Datum::VarBit(b))
        | (Datum::Bit(a), Datum::VarBit(b))
        | (Datum::VarBit(a), Datum::Bit(b)) => Ok(a.cmp(b)),
        (Datum::Uuid(a), Datum::Uuid(b)) => Ok(a.cmp(b)),
        (Datum::Inet(a), Datum::Inet(b)) => Ok(compare_inet(a, b)),
        (Datum::Cidr(a), Datum::Cidr(b)) => Ok(compare_cidr(a, b)),
        (Datum::Inet(a), Datum::Cidr(b)) => Ok(compare_inet(a, &Inet::from(*b))),
        (Datum::Cidr(a), Datum::Inet(b)) => Ok(compare_inet(&Inet::from(*a), b)),
        (Datum::MacAddr(a), Datum::MacAddr(b)) => Ok(a.as_bytes().cmp(b.as_bytes())),
        (Datum::MacAddr8(a), Datum::MacAddr8(b)) => Ok(a.as_bytes().cmp(b.as_bytes())),
        (Datum::MacAddr(a), Datum::MacAddr8(b)) => {
            Ok(rusty_types::network::MacAddr8::from_macaddr(*a)
                .as_bytes()
                .cmp(b.as_bytes()))
        }
        (Datum::MacAddr8(a), Datum::MacAddr(b)) => Ok(a
            .as_bytes()
            .cmp(rusty_types::network::MacAddr8::from_macaddr(*b).as_bytes())),
        (Datum::Money(a), Datum::Money(b)) => Ok(a.cents().cmp(&b.cents())),
        (Datum::PgLsn(a), Datum::PgLsn(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::Xid(a), Datum::Xid(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::Xid8(a), Datum::Xid8(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::Cid(a), Datum::Cid(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::Tid(a), Datum::Tid(b)) => Ok(a.cmp(b)),
        (Datum::Oid(a), Datum::Oid(b)) => Ok(a.cmp(b)),
        (Datum::TsVector(a), Datum::TsVector(b)) => Ok(compare_tsvectors(a, b)),
        (Datum::TsQuery(a), Datum::TsQuery(b)) => Ok(compare_tsqueries(a, b)),
        (Datum::RegClass(a), Datum::RegClass(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::RegType(a), Datum::RegType(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::RegProc(a), Datum::RegProc(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::RegNamespace(a), Datum::RegNamespace(b)) => Ok(a.0.cmp(&b.0)),
        (Datum::RegRole(a), Datum::RegRole(b)) => Ok(a.0.cmp(&b.0)),
        (
            Datum::Enum {
                oid: a_oid,
                label: a,
            },
            Datum::Enum {
                oid: b_oid,
                label: b,
            },
        ) if a_oid == b_oid => Ok(a.cmp(b)),
        (Datum::Array(a), Datum::Array(b)) => compare_arrays(a, b),
        (Datum::Range(a), Datum::Range(b)) => compare_range_datums(a, b),
        (Datum::Multirange(a), Datum::Multirange(b)) => Ok(a.to_string().cmp(&b.to_string())),
        _ => {
            if let (Some(left), Some(right)) = (temporal_micros(left), temporal_micros(right)) {
                return Ok(left.cmp(&right));
            }
            if is_numeric(left) && is_numeric(right) {
                return Ok(compare_numerics(left, right));
            }
            Err(FuncError::InvalidArgument(format!(
                "cannot compare type {} with type {}",
                left.type_name(),
                right.type_name()
            )))
        }
    }
}

/// Compares two arrays lexicographically, with NULL elements sorting after
/// non-NULL ones (PostgreSQL's default array comparison).
fn compare_arrays(left: &[Datum], right: &[Datum]) -> Result<Ordering, FuncError> {
    for (a, b) in left.iter().zip(right) {
        let ordering = match (a.is_null(), b.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_values(a, b)?,
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(left.len().cmp(&right.len()))
}

/// Compares two wrapped range datums.
fn compare_range_datums(left: &RangeDatum, right: &RangeDatum) -> Result<Ordering, FuncError> {
    match (left, right) {
        (RangeDatum::Int4(a), RangeDatum::Int4(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Int8(a), RangeDatum::Int8(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Numeric(a), RangeDatum::Numeric(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Date(a), RangeDatum::Date(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::Timestamp(a), RangeDatum::Timestamp(b)) => Ok(compare_ranges(a, b)),
        (RangeDatum::TimestampTz(a), RangeDatum::TimestampTz(b)) => Ok(compare_ranges(a, b)),
        _ => Err(FuncError::InvalidArgument(format!(
            "cannot compare type {} with type {}",
            left.type_name(),
            right.type_name()
        ))),
    }
}

/// Compares two ranges by emptiness, lower bound and upper bound.
fn compare_ranges<T: Ord>(
    left: &rusty_types::range::Range<T>,
    right: &rusty_types::range::Range<T>,
) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }
    let lower = compare_bounds(left.lower_bound(), right.lower_bound());
    if lower != Ordering::Equal {
        return lower;
    }
    compare_bounds(left.upper_bound(), right.upper_bound())
}

/// Compares two range bounds using PostgreSQL's ordering.
fn compare_bounds<T: Ord>(
    left: &rusty_types::range::Bound<T>,
    right: &rusty_types::range::Bound<T>,
) -> Ordering {
    use rusty_types::range::Bound;
    match (left, right) {
        (Bound::Unbounded, Bound::Unbounded) => Ordering::Equal,
        (Bound::Unbounded, _) => Ordering::Less,
        (_, Bound::Unbounded) => Ordering::Greater,
        (Bound::Included(a), Bound::Included(b)) | (Bound::Excluded(a), Bound::Excluded(b)) => {
            a.cmp(b)
        }
        (Bound::Included(a), Bound::Excluded(b)) => a.cmp(b).then(Ordering::Less),
        (Bound::Excluded(a), Bound::Included(b)) => a.cmp(b).then(Ordering::Greater),
    }
}

/// Compares an `inet` address and prefix as PostgreSQL's `network_cmp` does.
fn compare_inet(left: &Inet, right: &Inet) -> Ordering {
    compare_address(left.address(), right.address())
        .then_with(|| left.prefix().cmp(&right.prefix()))
}

/// Compares two `cidr` values.
fn compare_cidr(left: &Cidr, right: &Cidr) -> Ordering {
    compare_address(left.address(), right.address())
        .then_with(|| left.prefix().cmp(&right.prefix()))
}

/// Compares two IP addresses, IPv4 before IPv6.
fn compare_address(left: IpAddr, right: IpAddr) -> Ordering {
    match (left, right) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets().cmp(&b.octets()),
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets().cmp(&b.octets()),
        (IpAddr::V4(_), IpAddr::V6(_)) => Ordering::Less,
        (IpAddr::V6(_), IpAddr::V4(_)) => Ordering::Greater,
    }
}

/// Returns whether a datum belongs to the numeric type family.
fn is_numeric(value: &Datum) -> bool {
    matches!(
        value,
        Datum::Int2(_)
            | Datum::Int4(_)
            | Datum::Int8(_)
            | Datum::Float4(_)
            | Datum::Float8(_)
            | Datum::Numeric(_)
    )
}

/// The microsecond instant of a date/timestamp value.
fn temporal_micros(value: &Datum) -> Option<i128> {
    match value {
        Datum::Date(date) if !date.is_finite() => Some(if date.days() == i32::MAX {
            i128::MAX
        } else {
            i128::MIN
        }),
        Datum::Date(date) => Some(i128::from(date.days()) * MICROS_PER_DAY),
        Datum::Timestamp(timestamp) if !timestamp.is_finite() => {
            Some(if timestamp.micros() == i64::MAX {
                i128::MAX
            } else {
                i128::MIN
            })
        }
        Datum::Timestamp(timestamp) => Some(i128::from(timestamp.micros())),
        Datum::TimestampTz(timestamp) if !timestamp.is_finite() => {
            Some(if timestamp.micros() == i64::MAX {
                i128::MAX
            } else {
                i128::MIN
            })
        }
        Datum::TimestampTz(timestamp) => Some(i128::from(timestamp.micros())),
        _ => None,
    }
}

/// Compares two numeric-family values.
fn compare_numerics(left: &Datum, right: &Datum) -> Ordering {
    if matches!(left, Datum::Float4(_) | Datum::Float8(_))
        || matches!(right, Datum::Float4(_) | Datum::Float8(_))
    {
        return cmp_f64(as_f64(left), as_f64(right));
    }
    if matches!(left, Datum::Numeric(_)) || matches!(right, Datum::Numeric(_)) {
        return as_numeric(left).cmp(&as_numeric(right));
    }
    as_i64(left).cmp(&as_i64(right))
}

/// Converts a numeric-family value to `i64`.
fn as_i64(value: &Datum) -> i64 {
    match value {
        Datum::Int2(value) => i64::from(*value),
        Datum::Int4(value) => i64::from(*value),
        Datum::Int8(value) => *value,
        _ => 0,
    }
}

/// Converts a numeric-family value to `f64`.
fn as_f64(value: &Datum) -> f64 {
    match value {
        Datum::Int2(value) => f64::from(*value),
        Datum::Int4(value) => f64::from(*value),
        Datum::Int8(value) => *value as f64,
        Datum::Float4(value) => f64::from(*value),
        Datum::Float8(value) => *value,
        Datum::Numeric(value) => value.to_string().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// Converts a numeric-family value to `numeric`.
fn as_numeric(value: &Datum) -> Numeric {
    match value {
        Datum::Int2(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int4(value) => Numeric::from_i64(i64::from(*value)),
        Datum::Int8(value) => Numeric::from_i64(*value),
        Datum::Numeric(value) => value.clone(),
        _ => Numeric::zero(),
    }
}

/// Compares floats with PostgreSQL's ordering, where `NaN` is the largest value.
fn cmp_f64(left: f64, right: f64) -> Ordering {
    match (left.is_nan(), right.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
    }
}

/// Compares intervals as PostgreSQL does, treating a month as 30 days.
fn compare_intervals(left: &Interval, right: &Interval) -> Ordering {
    match (left.is_finite(), right.is_finite()) {
        (false, false) => left
            .is_positive_infinity()
            .cmp(&right.is_positive_infinity()),
        (false, true) => {
            if left.is_positive_infinity() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (true, false) => {
            if right.is_positive_infinity() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (true, true) => interval_micros(left).cmp(&interval_micros(right)),
    }
}

/// The approximate microsecond length of an interval.
fn interval_micros(value: &Interval) -> i128 {
    i128::from(value.months) * 30 * MICROS_PER_DAY
        + i128::from(value.days) * MICROS_PER_DAY
        + i128::from(value.micros)
}

/// Compares two tsvectors with PostgreSQL's `silly_cmp_tsvector` ordering.
fn compare_tsvectors(left: &TsVector, right: &TsVector) -> Ordering {
    tsvector_storage_size(left)
        .cmp(&tsvector_storage_size(right))
        .then_with(|| left.lexemes().len().cmp(&right.lexemes().len()))
        .then_with(|| compare_tsvector_lexemes(left, right))
}

/// Approximates the in-memory `VARSIZE` of a tsvector.
fn tsvector_storage_size(vector: &TsVector) -> usize {
    let mut data = 0usize;
    for lexeme in vector.lexemes() {
        data = data.saturating_add(lexeme.word.len());
        if !lexeme.positions.is_empty() {
            let aligned = (data + 1) & !1;
            data = aligned
                .saturating_add(2)
                .saturating_add(2 * lexeme.positions.len());
        }
    }
    8 + 4 * vector.lexemes().len() + data
}

/// Compares the lexemes of two tsvectors in PostgreSQL's order.
fn compare_tsvector_lexemes(left: &TsVector, right: &TsVector) -> Ordering {
    for (a, b) in left.lexemes().iter().zip(right.lexemes()) {
        let a_has_positions = !a.positions.is_empty();
        let b_has_positions = !b.positions.is_empty();
        if a_has_positions != b_has_positions {
            return if a_has_positions {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let word = a.word.cmp(&b.word);
        if word != Ordering::Equal {
            return word;
        }
        if a_has_positions {
            if a.positions.len() != b.positions.len() {
                return b.positions.len().cmp(&a.positions.len());
            }
            for ((a_position, a_weight), (b_position, b_weight)) in
                a.positions.iter().zip(&b.positions)
            {
                if a_position != b_position {
                    return b_position.cmp(a_position);
                }
                let a_weight = weight_rank(*a_weight);
                let b_weight = weight_rank(*b_weight);
                if a_weight != b_weight {
                    return b_weight.cmp(&a_weight);
                }
            }
        }
    }
    Ordering::Equal
}

/// The numeric weight of a tsvector position, with `A` highest.
const fn weight_rank(weight: Weight) -> u8 {
    match weight {
        Weight::A => 3,
        Weight::B => 2,
        Weight::C => 1,
        Weight::D => 0,
    }
}

/// Compares the top-level nodes of two tsqueries.
fn compare_tsqueries(left: &TsQuery, right: &TsQuery) -> Ordering {
    tsquery_item_count(left)
        .cmp(&tsquery_item_count(right))
        .then_with(|| compare_tsquery_nodes(left, right))
}

/// Counts the query items in a tsquery's internal representation.
fn tsquery_item_count(query: &TsQuery) -> usize {
    match query {
        TsQuery::Empty => 0,
        TsQuery::Lexeme(_) => 1,
        TsQuery::Not(operand) => 1 + tsquery_item_count(operand),
        TsQuery::And(left, right)
        | TsQuery::Or(left, right)
        | TsQuery::Phrase { left, right, .. } => {
            1 + tsquery_item_count(left) + tsquery_item_count(right)
        }
    }
}

/// Compares two tsquery trees, ordering operators before values.
fn compare_tsquery_nodes(left: &TsQuery, right: &TsQuery) -> Ordering {
    let left_rank = tsquery_node_rank(left);
    let right_rank = tsquery_node_rank(right);
    if left_rank != right_rank {
        return right_rank.cmp(&left_rank);
    }
    match (left, right) {
        (TsQuery::Empty, TsQuery::Empty) => Ordering::Equal,
        (TsQuery::Lexeme(a), TsQuery::Lexeme(b)) => a
            .word
            .cmp(&b.word)
            .then_with(|| a.weights.cmp(&b.weights))
            .then_with(|| a.prefix.cmp(&b.prefix)),
        (TsQuery::Not(a), TsQuery::Not(b)) => compare_tsquery_nodes(a, b),
        (TsQuery::And(a_left, a_right), TsQuery::And(b_left, b_right))
        | (TsQuery::Or(a_left, a_right), TsQuery::Or(b_left, b_right)) => {
            compare_tsquery_nodes(a_left, b_left)
                .then_with(|| compare_tsquery_nodes(a_right, b_right))
        }
        (
            TsQuery::Phrase {
                distance: a_distance,
                left: a_left,
                right: a_right,
            },
            TsQuery::Phrase {
                distance: b_distance,
                left: b_left,
                right: b_right,
            },
        ) => compare_tsquery_nodes(a_left, b_left)
            .then_with(|| compare_tsquery_nodes(a_right, b_right))
            .then_with(|| b_distance.cmp(a_distance)),
        _ => Ordering::Equal,
    }
}

/// The ordering rank of a tsquery node kind.
const fn tsquery_node_rank(query: &TsQuery) -> u8 {
    match query {
        TsQuery::Lexeme(_) | TsQuery::Empty => 1,
        TsQuery::And(_, _) => 2,
        TsQuery::Or(_, _) => 3,
        TsQuery::Phrase { .. } => 4,
        TsQuery::Not(_) => 5,
    }
}

/// Turns a comparison into a boolean datum.
fn compare(args: &[Datum], predicate: fn(Ordering) -> bool) -> Result<Datum, FuncError> {
    let ordering = compare_values(arg(args, 0), arg(args, 1))?;
    Ok(Datum::Bool(predicate(ordering)))
}

/// Returns argument `index`, or an error when the call is malformed.
fn arg(args: &[Datum], index: usize) -> &Datum {
    args.get(index).unwrap_or(&Datum::Null)
}

/// `eq(a, b)`.
pub(crate) fn eq(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_eq)
}

/// `ne(a, b)`.
pub(crate) fn ne(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_ne)
}

/// `lt(a, b)`.
pub(crate) fn lt(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_lt)
}

/// `le(a, b)`.
pub(crate) fn le(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_le)
}

/// `gt(a, b)`.
pub(crate) fn gt(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_gt)
}

/// `ge(a, b)`.
pub(crate) fn ge(args: &[Datum]) -> Result<Datum, FuncError> {
    compare(args, Ordering::is_ge)
}

/// The three-way comparison result as PostgreSQL's `int4` (`-1`, `0`, `1`).
pub(crate) fn cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let ordering = compare_values(arg(args, 0), arg(args, 1))?;
    Ok(Datum::Int4(ordering_to_int4(ordering)))
}

/// Encodes an ordering as PostgreSQL's `int4` comparison result.
const fn ordering_to_int4(ordering: Ordering) -> i32 {
    match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Extracts an enum label from a text-like or enum datum.
fn enum_label(value: &Datum) -> Option<&str> {
    match value {
        Datum::Text(text) => Some(text.as_str()),
        Datum::Enum { label, .. } => Some(label.as_str()),
        _ => None,
    }
}

/// Compares two enum values by their type's label order, falling back to
/// ordinary value comparison when no enum definition is available.
fn compare_enum_values(left: &Datum, right: &Datum) -> Result<Ordering, FuncError> {
    if let (Some(left_label), Some(right_label)) = (enum_label(left), enum_label(right)) {
        let definition = crate::hooks::resolve_enum(left)
            .or_else(|_| crate::hooks::resolve_enum(right))
            .or_else(|_| match left {
                Datum::Enum { oid, .. } => crate::hooks::resolve_enum(&Datum::Oid(*oid)),
                _ => Err(FuncError::UndefinedType("type \"enum\" does not exist".into())),
            })
            .ok();
        if let Some(definition) = definition
            && let (Some(left_order), Some(right_order)) = (
                definition.sort_order(left_label),
                definition.sort_order(right_label),
            )
        {
            return Ok(left_order.cmp(&right_order));
        }
        return Ok(left_label.cmp(right_label));
    }
    compare_values(left, right)
}

/// `enum_cmp(anyenum, anyenum)`.
fn enum_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let ordering = compare_enum_values(arg(args, 0), arg(args, 1))?;
    Ok(Datum::Int4(ordering_to_int4(ordering)))
}

/// `enum_eq(anyenum, anyenum)`.
fn enum_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? == Ordering::Equal,
    ))
}

/// `enum_ne(anyenum, anyenum)`.
fn enum_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? != Ordering::Equal,
    ))
}

/// `enum_lt(anyenum, anyenum)`.
fn enum_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? == Ordering::Less,
    ))
}

/// `enum_le(anyenum, anyenum)`.
fn enum_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? != Ordering::Greater,
    ))
}

/// `enum_gt(anyenum, anyenum)`.
fn enum_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? == Ordering::Greater,
    ))
}

/// `enum_ge(anyenum, anyenum)`.
fn enum_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        compare_enum_values(arg(args, 0), arg(args, 1))? != Ordering::Less,
    ))
}

/// Returns the larger of two arguments.
pub(crate) fn larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = arg(args, 0);
    let right = arg(args, 1);
    if compare_values(left, right)? == Ordering::Greater {
        Ok(left.clone())
    } else {
        Ok(right.clone())
    }
}

/// Returns the smaller of two arguments.
pub(crate) fn smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = arg(args, 0);
    let right = arg(args, 1);
    if compare_values(left, right)? == Ordering::Less {
        Ok(left.clone())
    } else {
        Ok(right.clone())
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// `bool(int4)`.
fn bool_from_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Int4(value)) => Ok(Datum::Bool(*value != 0)),
        other => Err(wrong_type("integer", other)),
    }
}

/// `bool(jsonb)`.
fn bool_from_jsonb(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = match args.first() {
        Some(Datum::Jsonb(text) | Datum::Json(text)) => text.as_str(),
        other => return Err(wrong_type("jsonb", other)),
    };
    let value =
        JsonValue::parse(text).map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    match value {
        JsonValue::Bool(value) => Ok(Datum::Bool(value)),
        JsonValue::Null => Ok(Datum::Null),
        _ => Err(FuncError::InvalidArgument(
            "cannot cast jsonb value to type boolean".into(),
        )),
    }
}

/// `char(int4)`.
fn char_from_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::Int4(value)) => *value,
        other => return Err(wrong_type("integer", other)),
    };
    let byte = i8::try_from(value)
        .map_err(|_| FuncError::OutOfRange("\"char\" out of range".into()))? as u8;
    let character = char::from(byte);
    Ok(Datum::Text(if character == '\0' {
        String::new()
    } else {
        character.to_string()
    }))
}

/// `char(text)`.
fn char_from_text(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Text(text)) => Ok(Datum::Text(
            text.chars()
                .next()
                .map(|character| character.to_string())
                .unwrap_or_default(),
        )),
        other => Err(wrong_type("text", other)),
    }
}

/// `not(boolean)`.
fn not(args: &[Datum]) -> Result<Datum, FuncError> {
    match arg(args, 0) {
        Datum::Bool(value) => Ok(Datum::Bool(!value)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// Extracts an optional boolean argument for three-valued logic.
fn bool_or_null(args: &[Datum], index: usize) -> Result<Option<bool>, FuncError> {
    match arg(args, index) {
        Datum::Null => Ok(None),
        Datum::Bool(value) => Ok(Some(*value)),
        other => Err(FuncError::InvalidArgument(format!(
            "expected boolean, got {}",
            other.type_name()
        ))),
    }
}

/// SQL `AND` with three-valued logic.
fn bool_and(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bool_or_null(args, 0)?;
    let right = bool_or_null(args, 1)?;
    Ok(if left == Some(false) || right == Some(false) {
        Datum::Bool(false)
    } else if left == Some(true) && right == Some(true) {
        Datum::Bool(true)
    } else {
        Datum::Null
    })
}

/// SQL `OR` with three-valued logic.
fn bool_or(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = bool_or_null(args, 0)?;
    let right = bool_or_null(args, 1)?;
    Ok(if left == Some(true) || right == Some(true) {
        Datum::Bool(true)
    } else if left == Some(false) && right == Some(false) {
        Datum::Bool(false)
    } else {
        Datum::Null
    })
}


fn in_range_err() -> FuncError {
    FuncError::InvalidArgument("invalid preceding or following size in window function".into())
}

fn bool_arg(args: &[Datum], idx: usize) -> Result<bool, FuncError> {
    match args.get(idx) {
        Some(Datum::Bool(v)) => Ok(*v),
        Some(other) => Err(FuncError::InvalidArgument(format!("expected bool, got {}", other.type_name()))),
        None => Err(FuncError::InvalidArgument("missing bool argument".into())),
    }
}

fn i64_arg(args: &[Datum], idx: usize) -> Result<i64, FuncError> {
    match args.get(idx) {
        Some(Datum::Int2(v)) => Ok(i64::from(*v)),
        Some(Datum::Int4(v)) => Ok(i64::from(*v)),
        Some(Datum::Int8(v)) => Ok(*v),
        Some(other) => Err(FuncError::InvalidArgument(format!("expected integer, got {}", other.type_name()))),
        None => Err(FuncError::InvalidArgument("missing integer argument".into())),
    }
}

fn f64_arg(args: &[Datum], idx: usize) -> Result<f64, FuncError> {
    match args.get(idx) {
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(other) => Err(FuncError::InvalidArgument(format!("expected float, got {}", other.type_name()))),
        None => Err(FuncError::InvalidArgument("missing float argument".into())),
    }
}

fn numeric_arg(args: &[Datum], idx: usize) -> Result<Numeric, FuncError> {
    match args.get(idx) {
        Some(Datum::Numeric(v)) => Ok(v.clone()),
        Some(other) => Err(FuncError::InvalidArgument(format!("expected numeric, got {}", other.type_name()))),
        None => Err(FuncError::InvalidArgument("missing numeric argument".into())),
    }
}

fn interval_arg(args: &[Datum], idx: usize) -> Result<Interval, FuncError> {
    match args.get(idx) {
        Some(Datum::Interval(v)) => Ok(*v),
        Some(other) => Err(FuncError::InvalidArgument(format!("expected interval, got {}", other.type_name()))),
        None => Err(FuncError::InvalidArgument("missing interval argument".into())),
    }
}

fn in_range_i32(val: i32, base: i32, offset: i32, sub: bool, less: bool) -> Result<bool, FuncError> {
    if offset < 0 { return Err(in_range_err()); }
    let off = if sub { -offset } else { offset };
    match base.checked_add(off) {
        None => Ok(if sub { !less } else { less }),
        Some(sum) => Ok(if less { val <= sum } else { val >= sum }),
    }
}
fn in_range_i64(val: i64, base: i64, offset: i64, sub: bool, less: bool) -> Result<bool, FuncError> {
    if offset < 0 { return Err(in_range_err()); }
    let off = if sub { -offset } else { offset };
    match base.checked_add(off) {
        None => Ok(if sub { !less } else { less }),
        Some(sum) => Ok(if less { val <= sum } else { val >= sum }),
    }
}
fn in_range_int4_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = i64_arg(args,0)? as i32; let base=i64_arg(args,1)? as i32; let offset=i64_arg(args,2)? as i32;
    let sub=bool_arg(args,3)?; let less=bool_arg(args,4)?; Ok(Datum::Bool(in_range_i32(val,base,offset,sub,less)?))
}
fn in_range_int4_int2(args: &[Datum]) -> Result<Datum, FuncError> { in_range_int4_int4(args) }
fn in_range_int4_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = i64_arg(args,0)?; let base=i64_arg(args,1)?; let offset=i64_arg(args,2)?;
    let sub=bool_arg(args,3)?; let less=bool_arg(args,4)?; Ok(Datum::Bool(in_range_i64(val,base,offset,sub,less)?))
}
fn in_range_int2_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = i64_arg(args,0)? as i32; let base=i64_arg(args,1)? as i32; let offset=i64_arg(args,2)? as i32;
    let sub=bool_arg(args,3)?; let less=bool_arg(args,4)?; Ok(Datum::Bool(in_range_i32(val,base,offset,sub,less)?))
}
fn in_range_int2_int2(args: &[Datum]) -> Result<Datum, FuncError> { in_range_int2_int4(args) }
fn in_range_int2_int8(args: &[Datum]) -> Result<Datum, FuncError> { in_range_int4_int8(args) }
fn in_range_int8_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = i64_arg(args,0)?; let base=i64_arg(args,1)?; let offset=i64_arg(args,2)?;
    let sub=bool_arg(args,3)?; let less=bool_arg(args,4)?; Ok(Datum::Bool(in_range_i64(val,base,offset,sub,less)?))
}

fn in_range_float(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = f64_arg(args, 0)?;
    let base = f64_arg(args, 1)?;
    let offset = f64_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if offset.is_nan() || offset < 0.0 { return Err(in_range_err()); }
    // PG rejects negative offset including -0? -0.0 < 0.0 is false, but PG treats -0 as okay.
    let mut off = offset;
    if sub { off = -off; }
    let sum = base + off;
    // handle infinite sum like overflow
    let result = if sum.is_infinite() {
        if sub { !less } else { less }
    } else if less { val <= sum } else { val >= sum };
    Ok(Datum::Bool(result))
}

fn in_range_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = numeric_arg(args, 0)?;
    let base = numeric_arg(args, 1)?;
    let offset = numeric_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if offset < Numeric::from_i64(0) { return Err(in_range_err()); }
    let sum = if sub { base.checked_sub(&offset) } else { base.checked_add(&offset) };
    let sum = sum.map_err(|e| FuncError::OutOfRange(e.to_string()))?;
    let cmp = val.cmp(&sum);
    let result = if less { cmp != std::cmp::Ordering::Greater } else { cmp != std::cmp::Ordering::Less };
    Ok(Datum::Bool(result))
}

fn interval_to_micros(i: &Interval) -> i128 {
    // approximate: months*30days + days + micros
    (i.months as i128) * 30 * 24 * 60 * 60 * 1_000_000 + (i.days as i128) * 24 * 60 * 60 * 1_000_000 + (i.micros as i128)
}

fn in_range_date_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(0) { Some(Datum::Date(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected date".into())) };
    let base = match args.get(1) { Some(Datum::Date(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected date".into())) };
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    // convert base date to timestamp at midnight, add interval
    let base_ts = Timestamp::from_micros((base.days() as i64) * 86_400_000_000);
    let off = if sub { Interval::new(-offset.months, -offset.days, -offset.micros) } else { offset };
    let sum = base_ts.add_interval(off).map_err(|e| FuncError::OutOfRange(e.to_string()))?;
    let val_ts = Timestamp::from_micros((val.days() as i64) * 86_400_000_000);
    let result = if less { val_ts <= sum } else { val_ts >= sum };
    Ok(Datum::Bool(result))
}

fn in_range_timestamp_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(0) { Some(Datum::Timestamp(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timestamp".into())) };
    let base = match args.get(1) { Some(Datum::Timestamp(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timestamp".into())) };
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    let off = if sub { Interval::new(-offset.months, -offset.days, -offset.micros) } else { offset };
    let sum = base.add_interval(off).map_err(|e| FuncError::OutOfRange(e.to_string()))?;
    let result = if less { val <= sum } else { val >= sum };
    Ok(Datum::Bool(result))
}

fn in_range_timestamptz_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(0) { Some(Datum::TimestampTz(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timestamptz".into())) };
    let base = match args.get(1) { Some(Datum::TimestampTz(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timestamptz".into())) };
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    let off = if sub { Interval::new(-offset.months, -offset.days, -offset.micros) } else { offset };
    let sum_ts = base.as_timestamp().add_interval(off).map_err(|e| FuncError::OutOfRange(e.to_string()))?;
    let sum = TimestampTz::from_micros(sum_ts.micros());
    let result = if less { val <= sum } else { val >= sum };
    Ok(Datum::Bool(result))
}

fn in_range_interval_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = interval_arg(args, 0)?;
    let base = interval_arg(args, 1)?;
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    let off = if sub { Interval::new(-offset.months, -offset.days, -offset.micros) } else { offset };
    let sum = Interval::new(
        base.months.checked_add(off.months).ok_or_else(|| FuncError::OutOfRange("interval out of range".into()))?,
        base.days.checked_add(off.days).ok_or_else(|| FuncError::OutOfRange("interval out of range".into()))?,
        base.micros.checked_add(off.micros).ok_or_else(|| FuncError::OutOfRange("interval out of range".into()))?,
    );
    let v = interval_to_micros(&val);
    let s = interval_to_micros(&sum);
    let result = if less { v <= s } else { v >= s };
    Ok(Datum::Bool(result))
}

fn in_range_time_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(0) { Some(Datum::Time(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected time".into())) };
    let base = match args.get(1) { Some(Datum::Time(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected time".into())) };
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    let off_micros = offset.micros as i64 + (offset.days as i64) * 24 * 60 * 60 * 1_000_000 + (offset.months as i64) * 30 * 24 * 60 * 60 * 1_000_000;
    let sum = if sub { base.micros() - off_micros } else { base.micros() + off_micros };
    let result = if less { val.micros() <= sum } else { val.micros() >= sum };
    Ok(Datum::Bool(result))
}

fn in_range_timetz_interval(args: &[Datum]) -> Result<Datum, FuncError> {
    let val = match args.get(0) { Some(Datum::TimeTz(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timetz".into())) };
    let base = match args.get(1) { Some(Datum::TimeTz(v)) => *v, _ => return Err(FuncError::InvalidArgument("expected timetz".into())) };
    let offset = interval_arg(args, 2)?;
    let sub = bool_arg(args, 3)?;
    let less = bool_arg(args, 4)?;
    if interval_to_micros(&offset) < 0 { return Err(in_range_err()); }
    let off_micros = offset.micros as i64 + (offset.days as i64) * 24 * 60 * 60 * 1_000_000;
    // timetz offset in seconds; compare in UTC-like micros
    let val_m = val.micros() - (val.offset_seconds() as i64) * 1_000_000;
    let base_m = base.micros() - (base.offset_seconds() as i64) * 1_000_000;
    let sum = if sub { base_m - off_micros } else { base_m + off_micros };
    let result = if less { val_m <= sum } else { val_m >= sum };
    Ok(Datum::Bool(result))
}

fn register_in_range(registry: &mut Registry) -> Result<(), FuncError> {
    use rusty_types::oid::{OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_NUMERIC, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_BOOL};
    scalar(registry, "in_range", &[OID_INT8, OID_INT8, OID_INT8, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int8_int8)?;
    scalar(registry, "in_range", &[OID_INT4, OID_INT4, OID_INT8, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int4_int8)?;
    scalar(registry, "in_range", &[OID_INT4, OID_INT4, OID_INT4, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int4_int4)?;
    scalar(registry, "in_range", &[OID_INT4, OID_INT4, OID_INT2, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int4_int2)?;
    scalar(registry, "in_range", &[OID_INT2, OID_INT2, OID_INT8, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int2_int8)?;
    scalar(registry, "in_range", &[OID_INT2, OID_INT2, OID_INT4, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int2_int4)?;
    scalar(registry, "in_range", &[OID_INT2, OID_INT2, OID_INT2, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_int2_int2)?;
    scalar(registry, "in_range", &[OID_FLOAT8, OID_FLOAT8, OID_FLOAT8, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_float)?;
    scalar(registry, "in_range", &[OID_FLOAT4, OID_FLOAT4, OID_FLOAT8, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_float)?;
    scalar(registry, "in_range", &[OID_NUMERIC, OID_NUMERIC, OID_NUMERIC, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_numeric)?;
    scalar(registry, "in_range", &[OID_DATE, OID_DATE, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_date_interval)?;
    scalar(registry, "in_range", &[OID_TIMESTAMP, OID_TIMESTAMP, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_timestamp_interval)?;
    scalar(registry, "in_range", &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_timestamptz_interval)?;
    scalar(registry, "in_range", &[OID_INTERVAL, OID_INTERVAL, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_interval_interval)?;
    scalar(registry, "in_range", &[OID_TIME, OID_TIME, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_time_interval)?;
    scalar(registry, "in_range", &[OID_TIMETZ, OID_TIMETZ, OID_INTERVAL, OID_BOOL, OID_BOOL], OID_BOOL, true, in_range_timetz_interval)?;
    Ok(())
}
