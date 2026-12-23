//! Catalog and utility types.
//!
//! These types mirror PostgreSQL's internal identifiers: tuple IDs,
//! transaction and command IDs, object ID vectors, write-ahead log locations,
//! and the `reg*` object-reference families.

use std::fmt;
use std::str::FromStr;

use crate::datum::Datum;
use crate::error::TypeError;

/// A tuple identifier: block number and item offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tid {
    /// Heap block number.
    pub block: u32,
    /// Item offset within the block.
    pub offset: u16,
}

impl Tid {
    /// Creates a tuple identifier.
    pub const fn new(block: u32, offset: u16) -> Self {
        Self { block, offset }
    }

    /// Parses `(block,offset)` or `block,offset`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text or values that
    /// do not fit the fields.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        let text = text
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
            .unwrap_or(text);
        let (block, offset) = text.split_once(',').ok_or_else(|| invalid_tid(input))?;
        let block: u32 = block.trim().parse().map_err(|_| invalid_tid(input))?;
        let offset: u16 = offset.trim().parse().map_err(|_| invalid_tid(input))?;
        Ok(Self { block, offset })
    }
}

impl fmt::Display for Tid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{})", self.block, self.offset)
    }
}

impl FromStr for Tid {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// A 32-bit transaction identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Xid(
    /// Transaction identifier value.
    pub u32,
);

impl fmt::Display for Xid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Xid {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim()
            .parse()
            .map(Self)
            .map_err(|_| TypeError::InvalidInput(format!("{s:?} is not a valid xid")))
    }
}

/// A 64-bit transaction identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Xid8(
    /// Transaction identifier value.
    pub u64,
);

impl fmt::Display for Xid8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Xid8 {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim()
            .parse()
            .map(Self)
            .map_err(|_| TypeError::InvalidInput(format!("{s:?} is not a valid xid8")))
    }
}

/// A 32-bit command identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cid(
    /// Command identifier value.
    pub u32,
);

impl fmt::Display for Cid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Cid {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim()
            .parse()
            .map(Self)
            .map_err(|_| TypeError::InvalidInput(format!("{s:?} is not a valid cid")))
    }
}

/// A vector of object identifiers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct OidVector(
    /// Object identifiers in vector order.
    pub Vec<u32>,
);

impl fmt::Display for OidVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, value) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(" ")?;
            }
            write!(f, "{value}")?;
        }
        Ok(())
    }
}

impl FromStr for OidVector {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        if text.is_empty() {
            return Ok(Self(Vec::new()));
        }
        text.split_whitespace()
            .map(|part| {
                part.parse()
                    .map_err(|_| TypeError::InvalidInput(format!("{s:?} is not a valid oidvector")))
            })
            .collect::<Result<Vec<u32>, TypeError>>()
            .map(Self)
    }
}

/// A vector of 16-bit integers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Int2Vector(
    /// Integer values in vector order.
    pub Vec<i16>,
);

impl fmt::Display for Int2Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, value) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(" ")?;
            }
            write!(f, "{value}")?;
        }
        Ok(())
    }
}

impl FromStr for Int2Vector {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        if text.is_empty() {
            return Ok(Self(Vec::new()));
        }
        text.split_whitespace()
            .map(|part| {
                part.parse().map_err(|_| {
                    TypeError::InvalidInput(format!("{s:?} is not a valid int2vector"))
                })
            })
            .collect::<Result<Vec<i16>, TypeError>>()
            .map(Self)
    }
}

/// A write-ahead log location.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgLsn(
    /// 64-bit log sequence value.
    pub u64,
);

impl PgLsn {
    /// Parses `X/Y`, where both parts are hexadecimal.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] when either part is missing or not
    /// a 32-bit hexadecimal value.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        let (high, low) = text.split_once('/').ok_or_else(|| invalid_lsn(input))?;
        let high = u32::from_str_radix(high.trim(), 16).map_err(|_| invalid_lsn(input))?;
        let low = u32::from_str_radix(low.trim(), 16).map_err(|_| invalid_lsn(input))?;
        Ok(Self((u64::from(high) << 32) | u64::from(low)))
    }

    /// Adds a byte count, returning `None` on overflow.
    pub fn checked_add(self, bytes: u64) -> Option<Self> {
        self.0.checked_add(bytes).map(Self)
    }

    /// Subtracts a byte count, returning `None` on underflow.
    pub fn checked_sub(self, bytes: u64) -> Option<Self> {
        self.0.checked_sub(bytes).map(Self)
    }

    /// Returns `self - other` as a signed byte count.
    pub fn difference(self, other: Self) -> i128 {
        i128::from(self.0) - i128::from(other.0)
    }
}

impl std::ops::Sub for PgLsn {
    type Output = i128;

    fn sub(self, other: Self) -> Self::Output {
        self.difference(other)
    }
}

impl fmt::Display for PgLsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:X}/{:X}", self.0 >> 32, self.0 & 0xffff_ffff)
    }
}

impl FromStr for PgLsn {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Catalog kind used by [`NameRegistry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegKind {
    /// Relations (`regclass`).
    Class,
    /// Types (`regtype`).
    Type,
    /// Functions and procedures (`regproc`).
    Proc,
    /// Namespaces (`regnamespace`).
    Namespace,
    /// Roles (`regrole`).
    Role,
}

/// Optional name resolver for the `reg*` types.
pub trait NameRegistry {
    /// Resolves a catalog name to an OID.
    fn lookup_name(&self, kind: RegKind, name: &str) -> Option<u32>;

    /// Resolves an OID back to a catalog name.
    ///
    /// The default returns `None`, so [`RegClass::to_text`] and friends fall
    /// back to the numeric OID.
    fn lookup_oid(&self, kind: RegKind, oid: u32) -> Option<String> {
        let _ = (kind, oid);
        None
    }
}

macro_rules! reg_type {
    ($name:ident, $kind:expr, $label:expr, $doc:expr) => {
        #[doc = $doc]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(
            /// The catalog OID.
            pub u32,
        );

        impl $name {
            /// Parses a numeric OID or resolves a name through `registry`.
            ///
            /// # Errors
            ///
            /// Returns [`TypeError::InvalidInput`] when the text is neither a
            /// valid OID nor resolvable by the registry.
            pub fn parse(
                input: &str,
                registry: Option<&dyn NameRegistry>,
            ) -> Result<Self, TypeError> {
                let text = input.trim();
                if let Ok(oid) = text.parse::<u32>() {
                    return Ok(Self(oid));
                }
                match registry.and_then(|registry| registry.lookup_name($kind, text)) {
                    Some(oid) => Ok(Self(oid)),
                    None => Err(TypeError::InvalidInput(format!(
                        concat!($label, " {:?} does not exist"),
                        text
                    ))),
                }
            }

            /// Returns the catalog OID.
            pub const fn oid(self) -> u32 {
                self.0
            }

            /// Renders the resolved name, or the numeric OID.
            pub fn to_text(self, registry: Option<&dyn NameRegistry>) -> String {
                registry
                    .and_then(|registry| registry.lookup_oid($kind, self.0))
                    .unwrap_or_else(|| self.0.to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = TypeError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s, None)
            }
        }
    };
}

reg_type!(
    RegClass,
    RegKind::Class,
    "relation",
    "A relation reference (`regclass`)."
);
reg_type!(
    RegType,
    RegKind::Type,
    "type",
    "A type reference (`regtype`)."
);
reg_type!(
    RegProc,
    RegKind::Proc,
    "function",
    "A function reference (`regproc`)."
);
reg_type!(
    RegNamespace,
    RegKind::Namespace,
    "namespace",
    "A namespace reference (`regnamespace`)."
);
reg_type!(
    RegRole,
    RegKind::Role,
    "role",
    "A role reference (`regrole`)."
);

/// An enum type and its labels in sort order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumType {
    /// Type OID.
    pub oid: u32,
    /// Labels in ascending sort order.
    pub labels: Vec<String>,
}

impl EnumType {
    /// Creates and validates an enum type.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for duplicate labels.
    pub fn new(oid: u32, labels: Vec<String>) -> Result<Self, TypeError> {
        let value = Self { oid, labels };
        value.validate()?;
        Ok(value)
    }

    /// Validates that labels are unique.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for duplicate labels.
    pub fn validate(&self) -> Result<(), TypeError> {
        for (index, label) in self.labels.iter().enumerate() {
            if self.labels[..index].contains(label) {
                return Err(TypeError::InvalidInput(format!(
                    "duplicate enum label {label:?}"
                )));
            }
        }
        Ok(())
    }

    /// Returns a label's sort order.
    pub fn sort_order(&self, label: &str) -> Option<usize> {
        self.labels.iter().position(|candidate| candidate == label)
    }

    /// Returns the label at a sort order.
    pub fn label(&self, sort_order: usize) -> Option<&str> {
        self.labels.get(sort_order).map(String::as_str)
    }

    /// Returns a label's sort order or an error when the label is unknown.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for an unknown label.
    pub fn validate_label(&self, label: &str) -> Result<usize, TypeError> {
        self.sort_order(label)
            .ok_or_else(|| TypeError::InvalidInput(format!("invalid enum label {label:?}")))
    }
}

/// A domain type over a base type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainType {
    /// Base type OID.
    pub base_oid: u32,
    /// Whether null values are rejected.
    pub not_null: bool,
    /// Optional default expression text.
    pub default: Option<String>,
    /// Check constraint expression texts.
    pub checks: Vec<String>,
}

impl DomainType {
    /// Creates a domain over `base_oid`.
    pub fn new(base_oid: u32) -> Self {
        Self {
            base_oid,
            not_null: false,
            default: None,
            checks: Vec::new(),
        }
    }

    /// Sets the not-null flag.
    pub fn with_not_null(mut self, not_null: bool) -> Self {
        self.not_null = not_null;
        self
    }

    /// Sets the default expression text.
    pub fn with_default(mut self, default: impl Into<String>) -> Self {
        self.default = Some(default.into());
        self
    }

    /// Adds a check expression text.
    pub fn add_check(&mut self, check: impl Into<String>) {
        self.checks.push(check.into());
    }

    /// Validates a value against the domain.
    ///
    /// The callback evaluates a check expression against the value, acting as
    /// the expression engine hook.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for a null in a not-null domain, a
    /// value whose OID differs from the base type, or a failed check.
    pub fn validate<F>(&self, value: &Datum, mut evaluate: F) -> Result<(), TypeError>
    where
        F: FnMut(&str, &Datum) -> Result<bool, TypeError>,
    {
        if value.is_null() {
            return if self.not_null {
                Err(TypeError::InvalidInput(
                    "domain does not allow null values".to_owned(),
                ))
            } else {
                Ok(())
            };
        }
        if value.type_oid() != self.base_oid {
            return Err(TypeError::InvalidInput(format!(
                "value of type {} is not valid for domain over OID {}",
                value.type_name(),
                self.base_oid
            )));
        }
        for check in &self.checks {
            if !evaluate(check, value)? {
                return Err(TypeError::InvalidInput(format!(
                    "domain check {check:?} failed"
                )));
            }
        }
        Ok(())
    }
}

/// Builds an invalid tid error.
fn invalid_tid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid tid"))
}

/// Builds an invalid pg_lsn error.
fn invalid_lsn(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid pg_lsn"))
}
