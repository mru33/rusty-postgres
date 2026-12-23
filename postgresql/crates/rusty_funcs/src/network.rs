//! Network address functions for `inet`, `cidr` and `macaddr`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rusty_types::datum::Datum;
use rusty_types::network::{Cidr, Inet};
use rusty_types::oid::{OID_BOOL, OID_CIDR, OID_INET, OID_INT4, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers network address functions.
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
    scalar(registry, "network", &[OID_INET], OID_CIDR, true, network)?;
    scalar(
        registry,
        "broadcast",
        &[OID_INET],
        OID_INET,
        true,
        broadcast,
    )?;
    scalar(registry, "family", &[OID_INET], OID_INT4, true, family_inet)?;
    scalar(registry, "family", &[OID_CIDR], OID_INT4, true, family_cidr)?;
    scalar(registry, "abbrev", &[OID_INET], OID_TEXT, true, abbrev_inet)?;
    scalar(registry, "abbrev", &[OID_CIDR], OID_TEXT, true, abbrev_cidr)?;

    for (name, function) in [
        (">>=", inet_contains as crate::function::ScalarFn),
        ("<<=", inet_contained),
        ("&&", inet_overlaps),
    ] {
        scalar(
            registry,
            name,
            &[OID_INET, OID_INET],
            OID_BOOL,
            true,
            function,
        )?;
    }
    for (name, function) in [
        (">>=", cidr_contains as crate::function::ScalarFn),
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

    scalar(registry, "macaddr8", &[OID_TEXT], OID_TEXT, true, macaddr8)?;
    Ok(())
}

/// Extracts an `inet` argument.
fn inet_arg(args: &[Datum], index: usize) -> Result<Inet, FuncError> {
    match args.get(index) {
        Some(Datum::Inet(value)) => Ok(*value),
        other => Err(wrong_type("inet", other)),
    }
}

/// Extracts a `cidr` argument.
fn cidr_arg(args: &[Datum], index: usize) -> Result<Cidr, FuncError> {
    match args.get(index) {
        Some(Datum::Cidr(value)) => Ok(*value),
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

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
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

/// `set_masklen(inet, integer)`.
fn set_masklen_inet(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = inet_arg(args, 0)?;
    let prefix = int_arg(args, 1)?;
    let prefix = u8::try_from(prefix)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid mask length: {prefix}")))?;
    Inet::new(value.address(), prefix)
        .map(Datum::Inet)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid mask length: {prefix}")))
}

/// `set_masklen(cidr, integer)`.
fn set_masklen_cidr(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = cidr_arg(args, 0)?;
    let prefix = int_arg(args, 1)?;
    let prefix = u8::try_from(prefix)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid mask length: {prefix}")))?;
    Cidr::new(value.address(), prefix)
        .map(Datum::Cidr)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid mask length: {prefix}")))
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

/// `inet >>= inet`: contains.
fn inet_contains(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        inet_arg(args, 0)?.contains(&inet_arg(args, 1)?),
    ))
}

/// `inet <<= inet`: contained by.
fn inet_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        inet_arg(args, 0)?.contained_by(&inet_arg(args, 1)?),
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

/// `macaddr8(text)`: recognized but not implemented.
fn macaddr8(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported("macaddr8 is not supported".into()))
}
