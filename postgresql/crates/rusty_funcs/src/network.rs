//! Network address functions and operators for `inet`, `cidr`, `macaddr` and
//! `macaddr8`.

use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rusty_types::datum::Datum;
use rusty_types::network::{Cidr, Inet};
use rusty_types::oid::{
    OID_BOOL, OID_CIDR, OID_INET, OID_INT4, OID_INT8, OID_MACADDR, OID_MACADDR8, OID_TEXT,
};

use crate::error::FuncError;
use crate::function::ScalarFn;
use crate::registry::{Registry, scalar};

/// Registers network address functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(registry, "host", &[OID_INET], OID_TEXT, true, host_inet)?;
    scalar(registry, "host", &[OID_CIDR], OID_TEXT, true, host_cidr)?;
    scalar(
        registry,
        "masklen",
        &[OID_INET],
        OID_INT4,
        true,
        masklen_inet,
    )?;
    scalar(
        registry,
        "masklen",
        &[OID_CIDR],
        OID_INT4,
        true,
        masklen_cidr,
    )?;
    scalar(
        registry,
        "set_masklen",
        &[OID_INET, OID_INT4],
        OID_INET,
        true,
        set_masklen_inet,
    )?;
    scalar(
        registry,
        "set_masklen",
        &[OID_CIDR, OID_INT4],
        OID_CIDR,
        true,
        set_masklen_cidr,
    )?;
    scalar(registry, "netmask", &[OID_INET], OID_INET, true, netmask)?;
    scalar(registry, "hostmask", &[OID_INET], OID_INET, true, hostmask)?;
    scalar(registry, "network", &[OID_INET], OID_CIDR, true, network)?;
    scalar(
        registry,
        "broadcast",
        &[OID_INET],
        OID_INET,
        true,
        broadcast,
    )?;
    scalar(
        registry,
        "inet_merge",
        &[OID_INET, OID_INET],
        OID_CIDR,
        true,
        inet_merge,
    )?;
    scalar(
        registry,
        "inet_same_family",
        &[OID_INET, OID_INET],
        OID_BOOL,
        true,
        inet_same_family,
    )?;
    scalar(registry, "family", &[OID_INET], OID_INT4, true, family_inet)?;
    scalar(registry, "family", &[OID_CIDR], OID_INT4, true, family_cidr)?;
    scalar(registry, "abbrev", &[OID_INET], OID_TEXT, true, abbrev_inet)?;
    scalar(registry, "abbrev", &[OID_CIDR], OID_TEXT, true, abbrev_cidr)?;

    // inet comparison operators and their named functions.
    for (symbol, name, function) in [
        ("=", "network_eq", inet_eq as ScalarFn),
        ("<>", "network_ne", inet_ne),
        ("<", "network_lt", inet_lt),
        ("<=", "network_le", inet_le),
        (">", "network_gt", inet_gt),
        (">=", "network_ge", inet_ge),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_INET, OID_INET],
            OID_BOOL,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_INET, OID_INET],
            OID_BOOL,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "network_cmp",
        &[OID_INET, OID_INET],
        OID_INT4,
        true,
        network_cmp,
    )?;
    scalar(
        registry,
        "network_smaller",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        network_smaller,
    )?;
    scalar(
        registry,
        "network_larger",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        network_larger,
    )?;

    // inet containment and overlap operators.
    for (symbol, name, function) in [
        ("<<", "network_sub", inet_contained_strict as ScalarFn),
        ("<<=", "network_subeq", inet_contained),
        (">>", "network_sup", inet_contains_strict),
        (">>=", "network_supeq", inet_contains),
        ("&&", "network_overlap", inet_overlaps),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_INET, OID_INET],
            OID_BOOL,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_INET, OID_INET],
            OID_BOOL,
            true,
            function,
        )?;
    }

    // cidr uses the inet operators through an implicit cast, but keep explicit
    // containment registrations for direct cidr calls.
    for (name, function) in [
        (">>=", cidr_contains as ScalarFn),
        ("<<=", cidr_contained),
        ("&&", cidr_overlaps),
    ] {
        scalar(
            registry,
            name,
            &[OID_CIDR, OID_CIDR],
            OID_BOOL,
            true,
            function,
        )?;
    }

    // inet bitwise and arithmetic operators.
    scalar(
        registry,
        "&",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        inet_and,
    )?;
    scalar(
        registry,
        "|",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        inet_or,
    )?;
    scalar(registry, "~", &[OID_INET], OID_INET, true, inet_not)?;
    scalar(
        registry,
        "inetand",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        inet_and,
    )?;
    scalar(
        registry,
        "inetor",
        &[OID_INET, OID_INET],
        OID_INET,
        true,
        inet_or,
    )?;
    scalar(registry, "inetnot", &[OID_INET], OID_INET, true, inet_not)?;
    scalar(
        registry,
        "+",
        &[OID_INET, OID_INT8],
        OID_INET,
        true,
        inet_add,
    )?;
    scalar(
        registry,
        "+",
        &[OID_INT8, OID_INET],
        OID_INET,
        true,
        int8_add_inet,
    )?;
    scalar(
        registry,
        "-",
        &[OID_INET, OID_INT8],
        OID_INET,
        true,
        inet_sub_int8,
    )?;
    scalar(
        registry,
        "-",
        &[OID_INET, OID_INET],
        OID_INT8,
        true,
        inet_sub_inet,
    )?;
    scalar(
        registry,
        "inetpl",
        &[OID_INET, OID_INT8],
        OID_INET,
        true,
        inet_add,
    )?;
    scalar(
        registry,
        "int8pl_inet",
        &[OID_INT8, OID_INET],
        OID_INET,
        true,
        int8_add_inet,
    )?;
    scalar(
        registry,
        "inetmi_int8",
        &[OID_INET, OID_INT8],
        OID_INET,
        true,
        inet_sub_int8,
    )?;
    scalar(
        registry,
        "inetmi",
        &[OID_INET, OID_INET],
        OID_INT8,
        true,
        inet_sub_inet,
    )?;

    // macaddr operators.
    for (symbol, name, function) in [
        ("=", "macaddr_eq", macaddr_eq as ScalarFn),
        ("<>", "macaddr_ne", macaddr_ne),
        ("<", "macaddr_lt", macaddr_lt),
        ("<=", "macaddr_le", macaddr_le),
        (">", "macaddr_gt", macaddr_gt),
        (">=", "macaddr_ge", macaddr_ge),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_MACADDR, OID_MACADDR],
            OID_BOOL,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_MACADDR, OID_MACADDR],
            OID_BOOL,
            true,
            function,
        )?;
    }
    for (symbol, name, function) in [
        ("&", "macaddr_and", macaddr_and as ScalarFn),
        ("|", "macaddr_or", macaddr_or),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_MACADDR, OID_MACADDR],
            OID_MACADDR,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_MACADDR, OID_MACADDR],
            OID_MACADDR,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "~",
        &[OID_MACADDR],
        OID_MACADDR,
        true,
        macaddr_not,
    )?;
    scalar(
        registry,
        "macaddr_not",
        &[OID_MACADDR],
        OID_MACADDR,
        true,
        macaddr_not,
    )?;
    scalar(
        registry,
        "trunc",
        &[OID_MACADDR],
        OID_MACADDR,
        true,
        trunc_macaddr,
    )?;
    scalar(
        registry,
        "macaddr_cmp",
        &[OID_MACADDR, OID_MACADDR],
        OID_INT4,
        true,
        crate::compare::cmp,
    )?;
    scalar(
        registry,
        "macaddr",
        &[OID_MACADDR8],
        OID_MACADDR,
        true,
        macaddr_from_macaddr8,
    )?;

    // macaddr8 operators.
    for (symbol, name, function) in [
        ("=", "macaddr8_eq", macaddr8_eq as ScalarFn),
        ("<>", "macaddr8_ne", macaddr8_ne),
        ("<", "macaddr8_lt", macaddr8_lt),
        ("<=", "macaddr8_le", macaddr8_le),
        (">", "macaddr8_gt", macaddr8_gt),
        (">=", "macaddr8_ge", macaddr8_ge),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_MACADDR8, OID_MACADDR8],
            OID_BOOL,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_MACADDR8, OID_MACADDR8],
            OID_BOOL,
            true,
            function,
        )?;
    }
    for (symbol, name, function) in [
        ("&", "macaddr8_and", macaddr8_and as ScalarFn),
        ("|", "macaddr8_or", macaddr8_or),
    ] {
        scalar(
            registry,
            symbol,
            &[OID_MACADDR8, OID_MACADDR8],
            OID_MACADDR8,
            true,
            function,
        )?;
        scalar(
            registry,
            name,
            &[OID_MACADDR8, OID_MACADDR8],
            OID_MACADDR8,
            true,
            function,
        )?;
    }
    scalar(
        registry,
        "~",
        &[OID_MACADDR8],
        OID_MACADDR8,
        true,
        macaddr8_not,
    )?;
    scalar(
        registry,
        "macaddr8_not",
        &[OID_MACADDR8],
        OID_MACADDR8,
        true,
        macaddr8_not,
    )?;
    scalar(
        registry,
        "trunc",
        &[OID_MACADDR8],
        OID_MACADDR8,
        true,
        trunc_macaddr8,
    )?;
    scalar(
        registry,
        "macaddr8_set7bit",
        &[OID_MACADDR8],
        OID_MACADDR8,
        true,
        macaddr8_set7bit,
    )?;
    scalar(
        registry,
        "macaddr8_cmp",
        &[OID_MACADDR8, OID_MACADDR8],
        OID_INT4,
        true,
        crate::compare::cmp,
    )?;
    scalar(
        registry,
        "macaddr8",
        &[OID_TEXT],
        OID_MACADDR8,
        true,
        macaddr8_text,
    )?;
    scalar(
        registry,
        "macaddr8",
        &[OID_MACADDR],
        OID_MACADDR8,
        true,
        macaddr8_from_macaddr,
    )?;
    scalar(registry, "cidr", &[OID_INET], OID_CIDR, true, inet_to_cidr)?;
    Ok(())
}

/// Extracts an `inet` argument.
fn inet_arg(args: &[Datum], index: usize) -> Result<Inet, FuncError> {
    match args.get(index) {
        Some(Datum::Inet(value)) => Ok(*value),
        Some(Datum::Cidr(value)) => Ok(Inet::from(*value)),
        other => Err(wrong_type("inet", other)),
    }
}

/// Extracts a `cidr` argument.
fn cidr_arg(args: &[Datum], index: usize) -> Result<Cidr, FuncError> {
    match args.get(index) {
        Some(Datum::Cidr(value)) => Ok(*value),
        Some(Datum::Inet(value)) => Cidr::new(value.network(), value.prefix())
            .map_err(|_| FuncError::InvalidArgument("invalid cidr value".into())),
        other => Err(wrong_type("cidr", other)),
    }
}

/// Extracts an `int4` argument.
fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an `int8` argument, accepting `int4` too.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        other => Err(wrong_type("bigint", other)),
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

/// `cidr(inet)`.
fn inet_to_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let cidr = Cidr::new(value.network(), value.prefix())
        .map_err(|_| FuncError::InvalidArgument("invalid cidr value".into()))?;
    Ok(Datum::Cidr(cidr))
}

/// `host(inet)`.
fn host_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(inet_arg(args, 0)?.address().to_string()))
}

/// `host(cidr)`.
fn host_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(cidr_arg(args, 0)?.address().to_string()))
}

/// `masklen(inet)`.
fn masklen_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(i32::from(inet_arg(args, 0)?.prefix())))
}

/// `masklen(cidr)`.
fn masklen_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(i32::from(cidr_arg(args, 0)?.prefix())))
}

/// Validates and converts a mask length.
fn masklen_arg(value: i32, address: IpAddr) -> Result<u8, FuncError> {
    let max = max_prefix(&address);
    if value < 0 || value > i32::from(max) {
        return Err(FuncError::InvalidArgument(format!(
            "invalid mask length: {value}"
        )));
    }
    Ok(value as u8)
}

/// `set_masklen(inet, integer)`.
fn set_masklen_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let prefix = masklen_arg(int_arg(args, 1)?, value.address())?;
    Inet::new(value.address(), prefix)
        .map(Datum::Inet)
        .map_err(|_| FuncError::InvalidArgument("invalid mask length".into()))
}

/// `set_masklen(cidr, integer)`.
fn set_masklen_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = cidr_arg(args, 0)?;
    let prefix = masklen_arg(int_arg(args, 1)?, value.address())?;
    Cidr::new(masked(value.address(), prefix), prefix)
        .map(Datum::Cidr)
        .map_err(|_| FuncError::InvalidArgument("invalid mask length".into()))
}

/// Returns the netmask for an address family and prefix.
fn mask_address(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(_) => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            IpAddr::V4(Ipv4Addr::from(mask))
        }
        IpAddr::V6(_) => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            IpAddr::V6(Ipv6Addr::from(mask))
        }
    }
}

/// `netmask(inet)`.
fn netmask(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let mask = mask_address(value.address(), value.prefix());
    let full = match mask {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    Inet::new(mask, full)
        .map(Datum::Inet)
        .map_err(|_| FuncError::Overflow)
}

/// `hostmask(inet)`: the complement of the netmask.
fn hostmask(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let mask = match mask_address(value.address(), value.prefix()) {
        IpAddr::V4(mask) => IpAddr::V4(Ipv4Addr::from(!u32::from(mask))),
        IpAddr::V6(mask) => IpAddr::V6(Ipv6Addr::from(!u128::from(mask))),
    };
    Inet::new(mask, max_prefix(&mask))
        .map(Datum::Inet)
        .map_err(|_| FuncError::Overflow)
}

/// `network(inet)`.
fn network(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    Cidr::new(value.network(), value.prefix())
        .map(Datum::Cidr)
        .map_err(|_| FuncError::InvalidArgument("invalid network address".into()))
}

/// `broadcast(inet)`.
fn broadcast(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let address = match (value.address(), value.prefix()) {
        (IpAddr::V4(address), prefix) => {
            let host = match prefix {
                0 => u32::MAX,
                32 => 0,
                prefix => (1_u32 << (32 - u32::from(prefix))) - 1,
            };
            IpAddr::V4(Ipv4Addr::from(u32::from(address) | host))
        }
        (IpAddr::V6(address), prefix) => {
            let host = match prefix {
                0 => u128::MAX,
                128 => 0,
                prefix => (1_u128 << (128 - u32::from(prefix))) - 1,
            };
            IpAddr::V6(Ipv6Addr::from(u128::from(address) | host))
        }
    };
    Inet::new(address, value.prefix())
        .map(Datum::Inet)
        .map_err(|_| FuncError::Overflow)
}

/// Returns the maximum prefix length for an address family.
const fn max_prefix(address: &IpAddr) -> u8 {
    match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// Clears host bits beyond `prefix`.
fn masked(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(address) => {
            let bits = u32::from(address);
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            IpAddr::V4(Ipv4Addr::from(bits & mask))
        }
        IpAddr::V6(address) => {
            let bits = u128::from(address);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            IpAddr::V6(Ipv6Addr::from(bits & mask))
        }
    }
}

/// Counts leading equal bits of two addresses of the same family.
fn common_prefix_bits(left: IpAddr, right: IpAddr) -> Option<u8> {
    match (left, right) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let diff = u32::from(a) ^ u32::from(b);
            Some(if diff == 0 {
                32
            } else {
                diff.leading_zeros() as u8
            })
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let diff = u128::from(a) ^ u128::from(b);
            Some(if diff == 0 {
                128
            } else {
                diff.leading_zeros() as u8
            })
        }
        _ => None,
    }
}

/// `inet_merge(inet, inet)`: the smallest CIDR containing both addresses.
fn inet_merge(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    let common = common_prefix_bits(left.network(), right.network()).ok_or_else(|| {
        FuncError::InvalidArgument("cannot merge addresses from different families".into())
    })?;
    let prefix = common.min(left.prefix()).min(right.prefix());
    let network = masked(left.network(), prefix);
    Cidr::new(network, prefix)
        .map(Datum::Cidr)
        .map_err(|_| FuncError::InvalidArgument("cannot merge addresses".into()))
}

/// `inet_same_family(inet, inet)`.
fn inet_same_family(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    Ok(Datum::Bool(matches!(
        (left.address(), right.address()),
        (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
    )))
}

/// `family(inet)`.
fn family_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(family(inet_arg(args, 0)?.address())))
}

/// `family(cidr)`.
fn family_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(family(cidr_arg(args, 0)?.address())))
}

/// Returns 4 or 6 for an address.
fn family(address: IpAddr) -> i32 {
    match address {
        IpAddr::V4(_) => 4,
        IpAddr::V6(_) => 6,
    }
}

/// `abbrev(inet)`.
fn abbrev_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    Ok(Datum::Text(abbreviate(value.address(), value.prefix())))
}

/// `abbrev(cidr)`.
fn abbrev_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = cidr_arg(args, 0)?;
    Ok(Datum::Text(abbreviate(value.address(), value.prefix())))
}

/// Abbreviates an address by dropping octets fully covered by the prefix.
fn abbreviate(address: IpAddr, prefix: u8) -> String {
    match address {
        IpAddr::V4(address) if prefix < 32 => {
            let octets = address.octets();
            let needed = usize::from(prefix).div_ceil(8).max(1);
            let shown: Vec<String> = octets[..needed].iter().map(u8::to_string).collect();
            format!("{}/{}", shown.join("."), prefix)
        }
        IpAddr::V4(address) => address.to_string(),
        IpAddr::V6(address) if prefix < 128 => format!("{address}/{prefix}"),
        IpAddr::V6(address) => address.to_string(),
    }
}

/// Compares two addresses before comparing prefixes.
fn compare_inet(left: &Inet, right: &Inet) -> Ordering {
    compare_address(left.address(), right.address())
        .then_with(|| left.prefix().cmp(&right.prefix()))
}

/// Compares two IP addresses, IPv4 first.
fn compare_address(left: IpAddr, right: IpAddr) -> Ordering {
    match (left, right) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets().cmp(&b.octets()),
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets().cmp(&b.octets()),
        (IpAddr::V4(_), IpAddr::V6(_)) => Ordering::Less,
        (IpAddr::V6(_), IpAddr::V4(_)) => Ordering::Greater,
    }
}

/// Converts an ordering to an int4 result.
fn ordering_to_int(ordering: Ordering) -> Datum {
    Datum::Int4(match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    })
}

/// `network_cmp(inet, inet)`.
fn network_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(ordering_to_int(compare_inet(
        &inet_arg(args, 0)?,
        &inet_arg(args, 1)?,
    )))
}

/// `network_smaller(inet, inet)`.
fn network_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    Ok(Datum::Inet(if compare_inet(&left, &right).is_le() {
        left
    } else {
        right
    }))
}

/// `network_larger(inet, inet)`.
fn network_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    Ok(Datum::Inet(if compare_inet(&left, &right).is_ge() {
        left
    } else {
        right
    }))
}

/// Macro for inet comparison operators.
macro_rules! inet_compare {
    ($name:ident, $predicate:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let ordering = compare_inet(&inet_arg(args, 0)?, &inet_arg(args, 1)?);
            let predicate: fn(Ordering) -> bool = $predicate;
            Ok(Datum::Bool(predicate(ordering)))
        }
    };
}

inet_compare!(inet_eq, Ordering::is_eq);
inet_compare!(inet_ne, Ordering::is_ne);
inet_compare!(inet_lt, Ordering::is_lt);
inet_compare!(inet_le, Ordering::is_le);
inet_compare!(inet_gt, Ordering::is_gt);
inet_compare!(inet_ge, Ordering::is_ge);

/// `inet >>= inet`: contains.
fn inet_contains(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        inet_arg(args, 0)?.contains(&inet_arg(args, 1)?),
    ))
}

/// `inet >> inet`: strictly contains (different prefix lengths).
fn inet_contains_strict(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    Ok(Datum::Bool(
        left.prefix() < right.prefix() && left.contains(&right),
    ))
}

/// `inet <<= inet`: contained by.
fn inet_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        inet_arg(args, 0)?.contained_by(&inet_arg(args, 1)?),
    ))
}

/// `inet << inet`: strictly contained by (different prefix lengths).
fn inet_contained_strict(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    Ok(Datum::Bool(
        left.prefix() > right.prefix() && left.contained_by(&right),
    ))
}

/// `inet && inet`: overlaps.
fn inet_overlaps(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        inet_arg(args, 0)?.overlaps(&inet_arg(args, 1)?),
    ))
}

/// `cidr >>= cidr`: contains.
fn cidr_contains(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        cidr_arg(args, 0)?.contains(&cidr_arg(args, 1)?),
    ))
}

/// `cidr <<= cidr`: contained by.
fn cidr_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        cidr_arg(args, 0)?.contained_by(&cidr_arg(args, 1)?),
    ))
}

/// `cidr && cidr`: overlaps.
fn cidr_overlaps(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        cidr_arg(args, 0)?.overlaps(&cidr_arg(args, 1)?),
    ))
}

/// Applies a byte-wise binary operation to two addresses of the same family.
fn address_binary(
    left: Inet,
    right: Inet,
    operation: fn(u32, u32) -> u32,
    operation6: fn(u128, u128) -> u128,
) -> Result<Inet, FuncError> {
    let address = match (left.address(), right.address()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            IpAddr::V4(Ipv4Addr::from(operation(u32::from(a), u32::from(b))))
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            IpAddr::V6(Ipv6Addr::from(operation6(u128::from(a), u128::from(b))))
        }
        _ => {
            return Err(FuncError::InvalidArgument(
                "cannot perform operation on addresses of different families".into(),
            ));
        }
    };
    // PostgreSQL's inet bitwise operators return an inet with the maximum
    // prefix length of the two operands? The reference displays no prefix when
    // the result is a host address; preserve the left operand's prefix.
    Inet::new(address, left.prefix()).map_err(|_| FuncError::Overflow)
}

/// `inet & inet`.
fn inet_and(args: &[Datum]) -> Result<Datum, FuncError> {
    address_binary(
        inet_arg(args, 0)?,
        inet_arg(args, 1)?,
        |a, b| a & b,
        |a, b| a & b,
    )
    .map(Datum::Inet)
}

/// `inet | inet`.
fn inet_or(args: &[Datum]) -> Result<Datum, FuncError> {
    address_binary(
        inet_arg(args, 0)?,
        inet_arg(args, 1)?,
        |a, b| a | b,
        |a, b| a | b,
    )
    .map(Datum::Inet)
}

/// `~ inet`.
fn inet_not(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let address = match value.address() {
        IpAddr::V4(address) => IpAddr::V4(Ipv4Addr::from(!u32::from(address))),
        IpAddr::V6(address) => IpAddr::V6(Ipv6Addr::from(!u128::from(address))),
    };
    Inet::new(address, value.prefix())
        .map(Datum::Inet)
        .map_err(|_| FuncError::Overflow)
}

/// Shifts an inet address by a signed integer number of addresses.
fn shift_inet(value: Inet, delta: i64) -> Result<Inet, FuncError> {
    let address = match value.address() {
        IpAddr::V4(address) => {
            let base = i128::from(u32::from(address));
            let shifted = base + i128::from(delta);
            if !(0..=i128::from(u32::MAX)).contains(&shifted) {
                return Err(FuncError::InvalidArgument("result is out of range".into()));
            }
            IpAddr::V4(Ipv4Addr::from(shifted as u32))
        }
        IpAddr::V6(address) => {
            let base = u128::from(address);
            let shifted = base as i128 + i128::from(delta);
            if shifted < 0 || shifted > (u128::MAX as i128) {
                return Err(FuncError::InvalidArgument("result is out of range".into()));
            }
            IpAddr::V6(Ipv6Addr::from(shifted as u128))
        }
    };
    Inet::new(address, value.prefix()).map_err(|_| FuncError::Overflow)
}

/// `inet + bigint`.
fn inet_add(args: &[Datum]) -> Result<Datum, FuncError> {
    shift_inet(inet_arg(args, 0)?, int8_arg(args, 1)?).map(Datum::Inet)
}

/// `bigint + inet`.
fn int8_add_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let delta = int8_arg(args, 0)?;
    shift_inet(inet_arg(args, 1)?, delta).map(Datum::Inet)
}

/// `inet - bigint`.
fn inet_sub_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let delta = int8_arg(args, 1)?
        .checked_neg()
        .ok_or_else(|| FuncError::InvalidArgument("result is out of range".into()))?;
    shift_inet(inet_arg(args, 0)?, delta).map(Datum::Inet)
}

/// `inet - inet`: the signed difference between two addresses.
fn inet_sub_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = inet_arg(args, 0)?;
    let right = inet_arg(args, 1)?;
    let difference = match (left.address(), right.address()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => i64::from(u32::from(a)) - i64::from(u32::from(b)),
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let a = u128::from(a);
            let b = u128::from(b);
            if a >= b {
                i64::try_from(a - b)
                    .map_err(|_| FuncError::InvalidArgument("result is out of range".into()))?
            } else {
                let diff = i64::try_from(b - a)
                    .map_err(|_| FuncError::InvalidArgument("result is out of range".into()))?;
                -diff
            }
        }
        _ => {
            return Err(FuncError::InvalidArgument(
                "cannot subtract addresses of different families".into(),
            ));
        }
    };
    Ok(Datum::Int8(difference))
}

// ---------------------------------------------------------------------------
// macaddr / macaddr8
// ---------------------------------------------------------------------------

/// Extracts a `macaddr` argument.
fn macaddr_arg(args: &[Datum], index: usize) -> Result<rusty_types::network::MacAddr, FuncError> {
    match args.get(index) {
        Some(Datum::MacAddr(value)) => Ok(*value),
        other => Err(wrong_type("macaddr", other)),
    }
}

/// Extracts a `macaddr8` argument.
fn macaddr8_arg(args: &[Datum], index: usize) -> Result<rusty_types::network::MacAddr8, FuncError> {
    match args.get(index) {
        Some(Datum::MacAddr8(value)) => Ok(*value),
        other => Err(wrong_type("macaddr8", other)),
    }
}

/// Macro for byte-array comparison operators.
macro_rules! mac_compare {
    ($name:ident, $arg:ident, $predicate:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = $arg(args, 0)?;
            let right = $arg(args, 1)?;
            let predicate: fn(Ordering) -> bool = $predicate;
            Ok(Datum::Bool(predicate(
                left.as_bytes().cmp(right.as_bytes()),
            )))
        }
    };
}

mac_compare!(macaddr_eq, macaddr_arg, Ordering::is_eq);
mac_compare!(macaddr_ne, macaddr_arg, Ordering::is_ne);
mac_compare!(macaddr_lt, macaddr_arg, Ordering::is_lt);
mac_compare!(macaddr_le, macaddr_arg, Ordering::is_le);
mac_compare!(macaddr_gt, macaddr_arg, Ordering::is_gt);
mac_compare!(macaddr_ge, macaddr_arg, Ordering::is_ge);
mac_compare!(macaddr8_eq, macaddr8_arg, Ordering::is_eq);
mac_compare!(macaddr8_ne, macaddr8_arg, Ordering::is_ne);
mac_compare!(macaddr8_lt, macaddr8_arg, Ordering::is_lt);
mac_compare!(macaddr8_le, macaddr8_arg, Ordering::is_le);
mac_compare!(macaddr8_gt, macaddr8_arg, Ordering::is_gt);
mac_compare!(macaddr8_ge, macaddr8_arg, Ordering::is_ge);

/// `macaddr & macaddr`.
fn macaddr_and(args: &[Datum]) -> Result<Datum, FuncError> {
    let left_value = macaddr_arg(args, 0)?;
    let right_value = macaddr_arg(args, 1)?;
    let left = left_value.as_bytes();
    let right = right_value.as_bytes();
    let bytes = [
        left[0] & right[0],
        left[1] & right[1],
        left[2] & right[2],
        left[3] & right[3],
        left[4] & right[4],
        left[5] & right[5],
    ];
    Ok(Datum::MacAddr(rusty_types::network::MacAddr::from_bytes(
        bytes,
    )))
}

/// `macaddr | macaddr`.
fn macaddr_or(args: &[Datum]) -> Result<Datum, FuncError> {
    let left_value = macaddr_arg(args, 0)?;
    let right_value = macaddr_arg(args, 1)?;
    let left = left_value.as_bytes();
    let right = right_value.as_bytes();
    let bytes = [
        left[0] | right[0],
        left[1] | right[1],
        left[2] | right[2],
        left[3] | right[3],
        left[4] | right[4],
        left[5] | right[5],
    ];
    Ok(Datum::MacAddr(rusty_types::network::MacAddr::from_bytes(
        bytes,
    )))
}

/// `~ macaddr`.
fn macaddr_not(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr_arg(args, 0)?;
    let bytes = value.as_bytes();
    let bytes = [
        !bytes[0], !bytes[1], !bytes[2], !bytes[3], !bytes[4], !bytes[5],
    ];
    Ok(Datum::MacAddr(rusty_types::network::MacAddr::from_bytes(
        bytes,
    )))
}

/// `trunc(macaddr)`.
fn trunc_macaddr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr_arg(args, 0)?;
    let bytes = value.as_bytes();
    Ok(Datum::MacAddr(rusty_types::network::MacAddr::from_bytes([
        bytes[0], bytes[1], bytes[2], 0, 0, 0,
    ])))
}

/// `macaddr(macaddr8)`.
fn macaddr_from_macaddr8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr8_arg(args, 0)?;
    let bytes = value.as_bytes();
    if bytes[3] != 0xff || bytes[4] != 0xfe {
        return Err(FuncError::InvalidArgument(
            "macaddr8 data out of range to convert to macaddr".into(),
        ));
    }
    Ok(Datum::MacAddr(rusty_types::network::MacAddr::from_bytes([
        bytes[0], bytes[1], bytes[2], bytes[5], bytes[6], bytes[7],
    ])))
}

/// `macaddr8 & macaddr8`.
fn macaddr8_and(args: &[Datum]) -> Result<Datum, FuncError> {
    let left_value = macaddr8_arg(args, 0)?;
    let right_value = macaddr8_arg(args, 1)?;
    let left = left_value.as_bytes();
    let right = right_value.as_bytes();
    let mut bytes = [0u8; 8];
    for index in 0..8 {
        bytes[index] = left[index] & right[index];
    }
    Ok(Datum::MacAddr8(rusty_types::network::MacAddr8::from_bytes(
        bytes,
    )))
}

/// `macaddr8 | macaddr8`.
fn macaddr8_or(args: &[Datum]) -> Result<Datum, FuncError> {
    let left_value = macaddr8_arg(args, 0)?;
    let right_value = macaddr8_arg(args, 1)?;
    let left = left_value.as_bytes();
    let right = right_value.as_bytes();
    let mut bytes = [0u8; 8];
    for index in 0..8 {
        bytes[index] = left[index] | right[index];
    }
    Ok(Datum::MacAddr8(rusty_types::network::MacAddr8::from_bytes(
        bytes,
    )))
}

/// `~ macaddr8`.
fn macaddr8_not(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr8_arg(args, 0)?;
    let bytes = value.as_bytes();
    let mut bytes_out = [0u8; 8];
    for index in 0..8 {
        bytes_out[index] = !bytes[index];
    }
    Ok(Datum::MacAddr8(rusty_types::network::MacAddr8::from_bytes(
        bytes_out,
    )))
}

/// `trunc(macaddr8)`.
fn trunc_macaddr8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr8_arg(args, 0)?;
    let bytes = value.as_bytes();
    Ok(Datum::MacAddr8(rusty_types::network::MacAddr8::from_bytes(
        [bytes[0], bytes[1], bytes[2], 0, 0, 0, 0, 0],
    )))
}

/// `macaddr8_set7bit(macaddr8)`.
fn macaddr8_set7bit(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr8_arg(args, 0)?;
    let bytes = value.as_bytes();
    let mut out = *bytes;
    out[0] |= 0x02;
    Ok(Datum::MacAddr8(rusty_types::network::MacAddr8::from_bytes(
        out,
    )))
}

/// `macaddr8(text)`.
fn macaddr8_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let text = match args.first() {
        Some(Datum::Text(value)) => value,
        other => return Err(wrong_type("text", other)),
    };
    text.parse::<rusty_types::network::MacAddr8>()
        .map(Datum::MacAddr8)
        .map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type macaddr8: {text:?}"
            ))
        })
}

/// `macaddr8(macaddr)`.
fn macaddr8_from_macaddr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = macaddr_arg(args, 0)?;
    Ok(Datum::MacAddr8(
        rusty_types::network::MacAddr8::from_macaddr(value),
    ))
}
