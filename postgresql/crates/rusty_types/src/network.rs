//! Network address types.
//!
//! [`Inet`] combines an IPv4 or IPv6 address with a prefix length and accepts
//! host bits. [`Cidr`] requires a network address with all host bits clear.
//! [`MacAddr`] is a six-byte Ethernet address.
//!
//! Containment helpers mirror PostgreSQL's `>>=` (contains), `<<`
//! (contained by), and `&&` (overlaps) operators for addresses of the same
//! family.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use crate::error::TypeError;

/// An IPv4 or IPv6 address with a prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Inet {
    address: IpAddr,
    prefix: u8,
}

impl Inet {
    /// Creates an address/prefix pair.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the prefix exceeds the address
    /// family's bit width.
    pub fn new(address: IpAddr, prefix: u8) -> Result<Self, TypeError> {
        if prefix > max_prefix(&address) {
            return Err(TypeError::OutOfRange(format!(
                "prefix {prefix} for {address}"
            )));
        }
        Ok(Self { address, prefix })
    }

    /// Returns the address, including host bits.
    pub const fn address(&self) -> IpAddr {
        self.address
    }

    /// Returns the prefix length.
    pub const fn prefix(&self) -> u8 {
        self.prefix
    }

    /// Returns the network address with host bits cleared.
    pub fn network(&self) -> IpAddr {
        masked(self.address, self.prefix)
    }

    /// Implements `>>=`: returns `true` when this network covers `other`.
    pub fn contains(&self, other: &Self) -> bool {
        same_family(self.address, other.address)
            && self.prefix <= other.prefix
            && self.network() == masked(other.address, self.prefix)
    }

    /// Implements `<<`: returns `true` when `other` covers this network.
    pub fn contained_by(&self, other: &Self) -> bool {
        other.contains(self)
    }

    /// Implements `&&`: returns `true` when the networks share addresses.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.contains(other) || other.contains(self)
    }
}

impl fmt::Display for Inet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix == max_prefix(&self.address) {
            write!(f, "{}", self.address)
        } else {
            write!(f, "{}/{}", self.address, self.prefix)
        }
    }
}

impl FromStr for Inet {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = parse_address_prefix(s)?;
        Self::new(address, prefix)
    }
}

/// A network address with a prefix length and no host bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Creates a CIDR block from a network address and prefix.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] for an invalid prefix and
    /// [`TypeError::InvalidInput`] when `address` has host bits set.
    pub fn new(address: IpAddr, prefix: u8) -> Result<Self, TypeError> {
        if prefix > max_prefix(&address) {
            return Err(TypeError::OutOfRange(format!(
                "prefix {prefix} for {address}"
            )));
        }
        if masked(address, prefix) != address {
            return Err(TypeError::InvalidInput(format!(
                "{address}/{prefix} has host bits set"
            )));
        }
        Ok(Self {
            network: address,
            prefix,
        })
    }

    /// Returns the network address.
    pub const fn address(&self) -> IpAddr {
        self.network
    }

    /// Returns the prefix length.
    pub const fn prefix(&self) -> u8 {
        self.prefix
    }

    /// Implements `>>=`: returns `true` when this block covers `other`.
    pub fn contains(&self, other: &Self) -> bool {
        same_family(self.network, other.network)
            && self.prefix <= other.prefix
            && self.network == masked(other.network, self.prefix)
    }

    /// Implements `<<`: returns `true` when `other` covers this block.
    pub fn contained_by(&self, other: &Self) -> bool {
        other.contains(self)
    }

    /// Implements `&&`: returns `true` when the blocks share addresses.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.contains(other) || other.contains(self)
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

impl FromStr for Cidr {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = parse_address_prefix(s)?;
        Self::new(address, prefix)
    }
}

impl From<Cidr> for Inet {
    fn from(value: Cidr) -> Self {
        Self {
            address: value.network,
            prefix: value.prefix,
        }
    }
}

/// A six-byte Ethernet (MAC) address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MacAddr([u8; 6]);

impl MacAddr {
    /// Creates a MAC address from six bytes.
    pub const fn from_bytes(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }

    /// Returns the six bytes.
    pub const fn as_bytes(&self) -> &[u8; 6] {
        &self.0
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for MacAddr {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        let mut bytes = [0u8; 6];
        if text.contains(':') || text.contains('-') {
            let separator = if text.contains(':') { ':' } else { '-' };
            let parts: Vec<&str> = text.split(separator).collect();
            if parts.len() != 6 {
                return Err(invalid_mac(s));
            }
            for (index, part) in parts.iter().enumerate() {
                if part.is_empty() || part.len() > 2 {
                    return Err(invalid_mac(s));
                }
                bytes[index] = u8::from_str_radix(part, 16).map_err(|_| invalid_mac(s))?;
            }
        } else if text.len() == 12 {
            for (index, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
                let chunk = std::str::from_utf8(chunk).map_err(|_| invalid_mac(s))?;
                bytes[index] = u8::from_str_radix(chunk, 16).map_err(|_| invalid_mac(s))?;
            }
        } else {
            return Err(invalid_mac(s));
        }
        Ok(Self(bytes))
    }
}

/// An eight-byte EUI-64 MAC address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MacAddr8([u8; 8]);

impl MacAddr8 {
    /// Creates an EUI-64 address from eight bytes.
    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(bytes)
    }

    /// Returns the eight bytes.
    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }

    /// Expands a six-byte MAC address by inserting `ff:fe`.
    pub const fn from_macaddr(address: MacAddr) -> Self {
        let bytes = address.0;
        Self([
            bytes[0], bytes[1], bytes[2], 0xff, 0xfe, bytes[3], bytes[4], bytes[5],
        ])
    }
}

impl From<MacAddr> for MacAddr8 {
    fn from(value: MacAddr) -> Self {
        Self::from_macaddr(value)
    }
}

impl fmt::Display for MacAddr8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for MacAddr8 {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        let parts: Vec<&str> = if text.contains(':') || text.contains('-') {
            let separator = if text.contains(':') { ':' } else { '-' };
            text.split(separator).collect()
        } else if text.len() == 12 || text.len() == 16 {
            text.as_bytes()
                .chunks_exact(2)
                .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
                .collect()
        } else {
            return Err(invalid_mac8(s));
        };
        if parts.len() != 6 && parts.len() != 8 {
            return Err(invalid_mac8(s));
        }
        let mut bytes = [0u8; 8];
        for (index, part) in parts.iter().enumerate() {
            if part.is_empty() || part.len() > 2 {
                return Err(invalid_mac8(s));
            }
            let value = u8::from_str_radix(part, 16).map_err(|_| invalid_mac8(s))?;
            if parts.len() == 6 {
                if index < 3 {
                    bytes[index] = value;
                } else if index == 3 {
                    bytes[3] = 0xff;
                    bytes[4] = 0xfe;
                    bytes[5] = value;
                } else {
                    bytes[index + 2] = value;
                }
            } else {
                bytes[index] = value;
            }
        }
        Ok(Self(bytes))
    }
}

/// Builds an invalid MAC address error.
fn invalid_mac8(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid MAC address"))
}

/// Returns the maximum prefix for an address family.
const fn max_prefix(address: &IpAddr) -> u8 {
    match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// Returns whether both addresses belong to the same family.
const fn same_family(left: IpAddr, right: IpAddr) -> bool {
    matches!(
        (left, right),
        (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
    )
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

/// Parses `address[/prefix]`, defaulting to a full-length prefix.
fn parse_address_prefix(input: &str) -> Result<(IpAddr, u8), TypeError> {
    let text = input.trim();
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => {
            let prefix: u8 = prefix
                .parse()
                .map_err(|_| TypeError::InvalidInput(format!("invalid prefix in {input:?}")))?;
            (address, Some(prefix))
        }
        None => (text, None),
    };
    let address: IpAddr = address
        .parse()
        .map_err(|_| TypeError::InvalidInput(format!("{input:?} is not a valid address")))?;
    let prefix = prefix.unwrap_or_else(|| max_prefix(&address));
    Ok((address, prefix))
}

/// Builds an invalid MAC address error.
fn invalid_mac(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid MAC address"))
}
