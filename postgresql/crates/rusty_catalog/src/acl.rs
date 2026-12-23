//! Access-control lists for catalog objects.
//!
//! PostgreSQL stores per-object grants as `aclitem[]`: each item names a
//! grantee, a set of privileges and the grantor. A grantee of `PUBLIC` (OID
//! zero) applies to every role. An empty ACL means the owner-only default.

use std::fmt;

use crate::error::CatalogError;
use crate::oid::Oid;

/// The pseudo-role that receives a grant on behalf of every role.
pub const PUBLIC: Oid = Oid::INVALID;

/// One ACL privilege.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Privilege {
    /// `SELECT`.
    Select,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `TRUNCATE`.
    Truncate,
    /// `REFERENCES`.
    References,
    /// `TRIGGER`.
    Trigger,
    /// `EXECUTE`.
    Execute,
    /// `USAGE`.
    Usage,
    /// `CREATE`.
    Create,
    /// `CONNECT`.
    Connect,
    /// `TEMP`.
    Temporary,
    /// `MAINTAIN`.
    Maintain,
}

/// Every privilege, in the order used for display.
pub const ALL_PRIVILEGES: &[Privilege] = &[
    Privilege::Select,
    Privilege::Insert,
    Privilege::Update,
    Privilege::Delete,
    Privilege::Truncate,
    Privilege::References,
    Privilege::Trigger,
    Privilege::Execute,
    Privilege::Usage,
    Privilege::Create,
    Privilege::Connect,
    Privilege::Temporary,
    Privilege::Maintain,
];

impl Privilege {
    /// Returns the privilege's `aclitem` letter.
    pub const fn letter(self) -> char {
        match self {
            Self::Select => 'r',
            Self::Insert => 'a',
            Self::Update => 'w',
            Self::Delete => 'd',
            Self::Truncate => 'D',
            Self::References => 'x',
            Self::Trigger => 't',
            Self::Execute => 'X',
            Self::Usage => 'U',
            Self::Create => 'C',
            Self::Connect => 'c',
            Self::Temporary => 'T',
            Self::Maintain => 'm',
        }
    }

    /// Returns the privilege's SQL keyword.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
            Self::References => "REFERENCES",
            Self::Trigger => "TRIGGER",
            Self::Execute => "EXECUTE",
            Self::Usage => "USAGE",
            Self::Create => "CREATE",
            Self::Connect => "CONNECT",
            Self::Temporary => "TEMP",
            Self::Maintain => "MAINTAIN",
        }
    }

    /// Returns the bit this privilege occupies in [`Privileges`].
    pub const fn bit(self) -> u32 {
        match self {
            Self::Select => 1 << 0,
            Self::Insert => 1 << 1,
            Self::Update => 1 << 2,
            Self::Delete => 1 << 3,
            Self::Truncate => 1 << 4,
            Self::References => 1 << 5,
            Self::Trigger => 1 << 6,
            Self::Execute => 1 << 7,
            Self::Usage => 1 << 8,
            Self::Create => 1 << 9,
            Self::Connect => 1 << 10,
            Self::Temporary => 1 << 11,
            Self::Maintain => 1 << 12,
        }
    }

    /// Parses an `aclitem` privilege letter.
    pub const fn from_letter(letter: char) -> Option<Self> {
        match letter {
            'r' => Some(Self::Select),
            'a' => Some(Self::Insert),
            'w' => Some(Self::Update),
            'd' => Some(Self::Delete),
            'D' => Some(Self::Truncate),
            'x' => Some(Self::References),
            't' => Some(Self::Trigger),
            'X' => Some(Self::Execute),
            'U' => Some(Self::Usage),
            'C' => Some(Self::Create),
            'c' => Some(Self::Connect),
            'T' => Some(Self::Temporary),
            'm' => Some(Self::Maintain),
            _ => None,
        }
    }
}

impl fmt::Display for Privilege {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A set of ACL privileges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Privileges(u32);

impl Privileges {
    /// The empty set.
    pub const NONE: Self = Self(0);

    /// Every privilege.
    pub const ALL: Self = Self((1 << ALL_PRIVILEGES.len()) - 1);

    /// Builds a set from raw bits.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` when the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when `privilege` is in the set.
    pub const fn contains(self, privilege: Privilege) -> bool {
        self.0 & privilege.bit() != 0
    }

    /// Adds `privilege`.
    pub fn insert(&mut self, privilege: Privilege) {
        self.0 |= privilege.bit();
    }

    /// Removes `privilege`.
    pub fn remove(&mut self, privilege: Privilege) {
        self.0 &= !privilege.bit();
    }

    /// Returns the union of two sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the intersection of two sets.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns the privileges as `aclitem` letters in display order.
    pub fn letters(self) -> String {
        ALL_PRIVILEGES
            .iter()
            .filter(|privilege| self.contains(**privilege))
            .map(|privilege| privilege.letter())
            .collect()
    }

    /// Parses `aclitem` privilege letters.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an unknown letter.
    pub fn parse_letters(letters: &str) -> Result<Self, CatalogError> {
        let mut privileges = Self::NONE;
        for letter in letters.chars() {
            let privilege = Privilege::from_letter(letter).ok_or_else(|| {
                CatalogError::InvalidName(format!("unknown ACL privilege letter {letter:?}"))
            })?;
            privileges.insert(privilege);
        }
        Ok(privileges)
    }
}

impl fmt::Display for Privileges {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.letters())
    }
}

/// One `aclitem`: `grantee=privileges/grantor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AclItem {
    /// Role receiving the privileges, or [`PUBLIC`].
    pub grantee: Oid,
    /// The granted privileges.
    pub privileges: Privileges,
    /// Role that made the grant.
    pub grantor: Oid,
}

impl AclItem {
    /// Creates an ACL item.
    pub const fn new(grantee: Oid, privileges: Privileges, grantor: Oid) -> Self {
        Self {
            grantee,
            privileges,
            grantor,
        }
    }

    /// Renders the item in `aclitem` text form.
    ///
    /// Grantees and grantors are numeric OIDs; `PUBLIC` is the empty string.
    pub fn to_text(self) -> String {
        let grantee = if self.grantee == PUBLIC {
            String::new()
        } else {
            self.grantee.value().to_string()
        };
        format!(
            "{grantee}={}/{}",
            self.privileges.letters(),
            self.grantor.value()
        )
    }

    /// Parses one `aclitem`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] when the text is malformed.
    pub fn parse(text: &str) -> Result<Self, CatalogError> {
        let (grantee, rest) = text
            .split_once('=')
            .ok_or_else(|| CatalogError::InvalidName(format!("malformed ACL item {text:?}")))?;
        let (letters, grantor) = rest
            .split_once('/')
            .ok_or_else(|| CatalogError::InvalidName(format!("malformed ACL item {text:?}")))?;
        let grantee = if grantee.is_empty() {
            PUBLIC
        } else {
            parse_oid(grantee, "ACL grantee")?
        };
        let grantor = parse_oid(grantor, "ACL grantor")?;
        Ok(Self {
            grantee,
            privileges: Privileges::parse_letters(letters)?,
            grantor,
        })
    }
}

impl fmt::Display for AclItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_text())
    }
}

fn parse_oid(text: &str, what: &str) -> Result<Oid, CatalogError> {
    text.parse::<u32>()
        .map(Oid::new)
        .map_err(|_| CatalogError::InvalidName(format!("{what} is not an OID: {text:?}")))
}

/// An ordered list of ACL items.
///
/// An empty list is the owner-only default: the object's owner has every
/// privilege and no explicit grants exist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Acl {
    items: Vec<AclItem>,
}

impl Acl {
    /// Creates an ACL from its items.
    pub fn new(items: Vec<AclItem>) -> Self {
        Self { items }
    }

    /// Returns the ACL items.
    pub fn items(&self) -> &[AclItem] {
        &self.items
    }

    /// Returns `true` when the ACL has no explicit grants.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Returns the union of privileges granted to `grantee`.
    pub fn privileges_of(&self, grantee: Oid) -> Privileges {
        let mut result = Privileges::NONE;
        for item in &self.items {
            if item.grantee == grantee {
                result = result.union(item.privileges);
            }
        }
        result
    }

    /// Returns `true` when `grantee` holds `privilege`.
    pub fn has_privilege(&self, grantee: Oid, privilege: Privilege) -> bool {
        self.privileges_of(grantee).contains(privilege)
    }

    /// Grants `privileges` to `grantee`, recording `grantor`.
    ///
    /// An existing item for the grantee is extended.
    pub fn grant(&mut self, grantor: Oid, grantee: Oid, privileges: Privileges) {
        if privileges.is_empty() {
            return;
        }
        if let Some(item) = self.items.iter_mut().find(|item| item.grantee == grantee) {
            item.privileges = item.privileges.union(privileges);
            item.grantor = grantor;
            return;
        }
        self.items.push(AclItem::new(grantee, privileges, grantor));
    }

    /// Revokes `privileges` from `grantee`, dropping the item when it becomes
    /// empty.
    pub fn revoke(&mut self, grantee: Oid, privileges: Privileges) {
        if let Some(item) = self.items.iter_mut().find(|item| item.grantee == grantee) {
            for privilege in ALL_PRIVILEGES {
                if privileges.contains(*privilege) {
                    item.privileges.remove(*privilege);
                }
            }
            if item.privileges.is_empty() {
                self.items.retain(|entry| entry.grantee != grantee);
            }
        }
    }

    /// Renders the ACL as PostgreSQL's array literal of `aclitem`s.
    pub fn to_text(&self) -> String {
        let items: Vec<String> = self.items.iter().map(|item| item.to_text()).collect();
        format!("{{{}}}", items.join(","))
    }

    /// Parses an ACL array literal.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] when the literal is malformed.
    pub fn parse(text: &str) -> Result<Self, CatalogError> {
        let inner = text
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .ok_or_else(|| CatalogError::InvalidName(format!("malformed ACL array {text:?}")))?;
        if inner.is_empty() {
            return Ok(Self::default());
        }
        let items = inner
            .split(',')
            .map(AclItem::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { items })
    }
}

impl fmt::Display for Acl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_text())
    }
}

#[cfg(test)]
mod tests {
    use super::{Acl, AclItem, PUBLIC, Privilege, Privileges};
    use crate::oid::Oid;

    #[test]
    fn privileges_render_and_parse() {
        let mut privileges = Privileges::NONE;
        privileges.insert(Privilege::Select);
        privileges.insert(Privilege::Update);
        assert_eq!(privileges.letters(), "rw");
        assert_eq!(Privileges::parse_letters("wr").unwrap(), privileges);
    }

    #[test]
    fn acl_text_roundtrips() {
        let mut acl = Acl::default();
        acl.grant(
            Oid::new(10),
            Oid::new(20),
            Privileges::from_bits(Privilege::Select.bit()),
        );
        acl.grant(
            Oid::new(10),
            PUBLIC,
            Privileges::from_bits(Privilege::Connect.bit()),
        );
        let text = acl.to_text();
        let parsed = Acl::parse(&text).unwrap();
        assert_eq!(parsed, acl);
        assert!(parsed.has_privilege(PUBLIC, Privilege::Connect));
    }

    #[test]
    fn revoke_drops_empty_items() {
        let mut acl = Acl::default();
        acl.grant(
            Oid::new(1),
            Oid::new(2),
            Privileges::from_bits(Privilege::Select.bit()),
        );
        acl.revoke(Oid::new(2), Privileges::from_bits(Privilege::Select.bit()));
        assert!(acl.is_empty());
    }

    #[test]
    fn acl_item_parses_public() {
        let item = AclItem::parse("=r/10").unwrap();
        assert_eq!(item.grantee, PUBLIC);
        assert!(item.privileges.contains(Privilege::Select));
        assert_eq!(item.grantor, Oid::new(10));
    }
}
