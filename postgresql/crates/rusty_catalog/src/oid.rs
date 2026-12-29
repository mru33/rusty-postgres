//! Object identifiers: the [`Oid`] newtype, PostgreSQL's well-known OIDs, and
//! the monotonic allocator.
//!
//! OIDs are unsigned 32-bit integers. `0` is `InvalidOid` and is never handed
//! out. PostgreSQL reserves everything below `FirstNormalObjectId` (16384) for
//! objects created by `initdb`/bootstrap, so OIDs assigned at runtime start at
//! `FirstNormalObjectId`.

use std::fmt;

use crate::error::CatalogError;

/// An object identifier, PostgreSQL's `Oid`.
///
/// The wrapper exists so an OID cannot be confused with an attribute number,
/// a typmod, or any other bare `u32` in catalog APIs.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(u32);

impl Oid {
    /// The invalid OID (`InvalidOid`, zero).
    pub const INVALID: Self = Self(0);

    /// Wraps a raw `u32` as an OID.
    ///
    /// Zero is accepted here so callers can represent `InvalidOid`; allocators
    /// never produce it.
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    /// Returns the raw `u32` value.
    pub const fn value(self) -> u32 {
        self.0
    }

    /// Returns `true` unless this is [`Oid::INVALID`].
    pub const fn is_valid(self) -> bool {
        self.0 != 0
    }

    /// Returns the next OID, wrapping from `u32::MAX` to `1` (never to `0`).
    pub const fn next(self) -> Self {
        let next = self.0.wrapping_add(1);
        if next == 0 { Self(1) } else { Self(next) }
    }
}

impl From<u32> for Oid {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<Oid> for u32 {
    fn from(oid: Oid) -> Self {
        oid.0
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({})", self.0)
    }
}

// ---------------------------------------------------------------------------
// Well-known OIDs
// ---------------------------------------------------------------------------

/// `FirstBootstrapObjectId`: the first OID reserved for `initdb`-created
/// objects (bootstrap relations and types).
pub const FIRST_BOOTSTRAP_OBJECT_ID: Oid = Oid::new(10_000);

/// `FirstNormalObjectId`: the first OID handed out after bootstrap. Fixed
/// catalog and bootstrap OIDs are all below this value.
pub const FIRST_NORMAL_OBJECT_ID: Oid = Oid::new(16_384);

/// `BOOTSTRAP_SUPERUSERID`: the bootstrap superuser role (`pg_authid.oid`).
pub const BOOTSTRAP_SUPERUSER: Oid = Oid::new(10);

/// `PG_DATABASE_OWNER`: the predefined `pg_database_owner` role.
pub const PG_DATABASE_OWNER_ROLE: Oid = Oid::new(6171);

/// `PG_CATALOG_NAMESPACE`: OID of the `pg_catalog` schema.
pub const PG_CATALOG_NAMESPACE: Oid = Oid::new(11);

/// `PG_TOAST_NAMESPACE`: OID of the `pg_toast` schema.
pub const PG_TOAST_NAMESPACE: Oid = Oid::new(99);

/// `PG_PUBLIC_NAMESPACE`: OID of the `public` schema.
pub const PUBLIC_NAMESPACE: Oid = Oid::new(2200);

/// OID of the `information_schema` namespace.
pub const INFORMATION_SCHEMA_NAMESPACE: Oid = Oid::new(13_293);

/// OID of the `template1` database.
pub const TEMPLATE1_DATABASE: Oid = Oid::new(1);

/// OID of the `template0` database.
pub const TEMPLATE0_DATABASE: Oid = Oid::new(4);

/// OID of the `postgres` database.
pub const POSTGRES_DATABASE: Oid = Oid::new(5);

/// OID of the `pg_tablespace` relation.
pub const PG_TABLESPACE_RELATION: Oid = Oid::new(1213);

/// OID of the `pg_type` relation.
pub const PG_TYPE_RELATION: Oid = Oid::new(1247);

/// OID of the `pg_attribute` relation.
pub const PG_ATTRIBUTE_RELATION: Oid = Oid::new(1249);

/// OID of the `pg_proc` relation.
pub const PG_PROC_RELATION: Oid = Oid::new(1255);

/// OID of the `pg_class` relation.
pub const PG_CLASS_RELATION: Oid = Oid::new(1259);

/// OID of the `pg_authid` relation.
pub const PG_AUTHID_RELATION: Oid = Oid::new(1260);

/// OID of the `pg_auth_members` relation.
pub const PG_AUTH_MEMBERS_RELATION: Oid = Oid::new(1261);

/// OID of the `pg_database` relation.
pub const PG_DATABASE_RELATION: Oid = Oid::new(1262);

/// OID of the `pg_am` relation.
pub const PG_AM_RELATION: Oid = Oid::new(2601);

/// OID of the `pg_constraint` relation.
pub const PG_CONSTRAINT_RELATION: Oid = Oid::new(2606);

/// OID of the `pg_depend` relation.
pub const PG_DEPEND_RELATION: Oid = Oid::new(2608);

/// OID of the `pg_index` relation.
pub const PG_INDEX_RELATION: Oid = Oid::new(2610);

/// OID of the `pg_inherits` relation.
pub const PG_INHERITS_RELATION: Oid = Oid::new(2611);

/// OID of the `pg_language` relation.
pub const PG_LANGUAGE_RELATION: Oid = Oid::new(2612);

/// OID of the `pg_namespace` relation.
pub const PG_NAMESPACE_RELATION: Oid = Oid::new(2615);

/// OID of the `pg_shdepend` relation.
pub const PG_SHDEPEND_RELATION: Oid = Oid::new(1214);

/// OID of the `pg_shdescription` relation.
pub const PG_SHDESCRIPTION_RELATION: Oid = Oid::new(2396);

/// OID of the `pg_attrdef` relation.
pub const PG_ATTRDEF_RELATION: Oid = Oid::new(2604);

/// OID of the `pg_description` relation.
pub const PG_DESCRIPTION_RELATION: Oid = Oid::new(2609);

/// OID of the `pg_rewrite` relation.
pub const PG_REWRITE_RELATION: Oid = Oid::new(2618);

/// OID of the `pg_statistic` relation.
pub const PG_STATISTIC_RELATION: Oid = Oid::new(2619);

/// OID of the `pg_trigger` relation.
pub const PG_TRIGGER_RELATION: Oid = Oid::new(2620);

/// OID of the `pg_extension` relation.
pub const PG_EXTENSION_RELATION: Oid = Oid::new(3079);

/// OID of the `pg_policy` relation.
pub const PG_POLICY_RELATION: Oid = Oid::new(3256);

/// OID of the `pg_partitioned_table` relation.
pub const PG_PARTITIONED_TABLE_RELATION: Oid = Oid::new(3350);

/// OID of the `pg_collation` relation.
pub const PG_COLLATION_RELATION: Oid = Oid::new(3456);

/// OID of the `pg_enum` relation.
pub const PG_ENUM_RELATION: Oid = Oid::new(3501);

/// OID of the `pg_subscription` relation.
pub const PG_SUBSCRIPTION_RELATION: Oid = Oid::new(6100);

/// OID of the `pg_subscription_rel` relation.
pub const PG_SUBSCRIPTION_REL_RELATION: Oid = Oid::new(6102);

/// OID of the `pg_publication` relation.
pub const PG_PUBLICATION_RELATION: Oid = Oid::new(6104);

/// OID of the `pg_publication_rel` relation.
pub const PG_PUBLICATION_REL_RELATION: Oid = Oid::new(6106);

/// OID of the `pg_publication_namespace` relation.
pub const PG_PUBLICATION_NAMESPACE_RELATION: Oid = Oid::new(6237);

/// OID of the built-in `btree` index access method (`pg_am.oid`).
pub const BTREE_AM: Oid = Oid::new(403);

/// OID of the built-in `brin` index access method (`pg_am.oid`).
pub const BRIN_AM: Oid = Oid::new(3580);

/// OID of the built-in `gin` index access method (`pg_am.oid`).
pub const GIN_AM: Oid = Oid::new(783);

/// OID of the built-in `heap` table access method (`pg_am.oid`).
pub const HEAP_AM: Oid = Oid::new(2);

/// OID of the built-in `columnar` table access method (`pg_am.oid`).
///
/// PostgreSQL numbers only its own access methods, so this OID is ours. It
/// stays below [`FIRST_BOOTSTRAP_OBJECT_ID`] so it never collides with an
/// allocator-produced OID.
pub const COLUMNAR_AM: Oid = Oid::new(8000);

// Type OIDs that `rusty_types` does not define. The values match
// PostgreSQL's `pg_type.oid` assignments.

/// `xid` (`transaction identifier`).
pub const OID_XID: Oid = Oid::new(28);

/// `cid` (`command identifier`).
pub const OID_CID: Oid = Oid::new(29);

/// `int2vector`.
pub const OID_INT2VECTOR: Oid = Oid::new(22);

/// `oidvector`.
pub const OID_OIDVECTOR: Oid = Oid::new(30);

/// `pg_node_tree`.
pub const OID_PG_NODE_TREE: Oid = Oid::new(194);

/// `unknown`.
pub const OID_UNKNOWN: Oid = Oid::new(705);

/// `varchar` (`character varying`).
pub const OID_VARCHAR: Oid = Oid::new(1043);

/// `bpchar` (`character`).
pub const OID_BPCHAR: Oid = Oid::new(1042);

/// `aclitem`.
pub const OID_ACLITEM: Oid = Oid::new(1033);

/// `aclitem[]`.
pub const OID_ACLITEM_ARRAY: Oid = Oid::new(1034);

/// `text[]`.
pub const OID_TEXT_ARRAY: Oid = Oid::new(1009);

/// `record`.
pub const OID_RECORD: Oid = Oid::new(2249);

/// `any`.
pub const OID_ANY: Oid = Oid::new(2276);

/// `void`.
pub const OID_VOID: Oid = Oid::new(2278);

/// `xid8` (`64-bit transaction identifier`).
pub const OID_XID8: Oid = Oid::new(5069);

// ---------------------------------------------------------------------------
// OID allocation
// ---------------------------------------------------------------------------

/// Monotonic, wraparound-aware OID allocator.
///
/// Allocation starts at [`FIRST_NORMAL_OBJECT_ID`] (or a caller-chosen start)
/// and walks upward to `u32::MAX`. When the range is used up the allocator
/// reports [`CatalogError::OutOfOids`] instead of wrapping into OIDs that are
/// reserved for bootstrap objects or already in use.
///
/// The allocator is deterministic and holds no global state, so tests can
/// create as many as they like.
#[derive(Clone, Debug)]
pub struct OidAllocator {
    start: u32,
    next: u32,
    remaining: u64,
}

impl OidAllocator {
    /// Creates an allocator starting at [`FIRST_NORMAL_OBJECT_ID`].
    pub const fn new() -> Self {
        Self::with_start(FIRST_NORMAL_OBJECT_ID)
    }

    /// Creates an allocator whose first OID is `start`.
    ///
    /// An invalid (`0`) start is clamped to `1`, because OID zero is reserved
    /// for `InvalidOid`.
    pub const fn with_start(start: Oid) -> Self {
        let start = if start.value() == 0 { 1 } else { start.value() };
        Self {
            start,
            next: start,
            remaining: (u32::MAX as u64) - (start as u64) + 1,
        }
    }

    /// Returns the OID the next successful allocation will produce, or
    /// [`Oid::INVALID`] once the allocator is exhausted.
    pub const fn next_oid(&self) -> Oid {
        Oid::new(self.next)
    }

    /// Returns the first OID of this allocator's range.
    pub const fn start(&self) -> Oid {
        Oid::new(self.start)
    }

    /// Returns how many OIDs can still be allocated.
    pub const fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Returns `true` when every OID in the range has been handed out.
    pub const fn is_exhausted(&self) -> bool {
        self.remaining == 0
    }

    /// Allocates the next OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::OutOfOids`] when the whole range has been used.
    pub fn allocate(&mut self) -> Result<Oid, CatalogError> {
        if self.remaining == 0 {
            return Err(CatalogError::OutOfOids);
        }
        let oid = Oid::new(self.next);
        self.remaining -= 1;
        self.next = if self.next == u32::MAX {
            self.start
        } else {
            self.next + 1
        };
        Ok(oid)
    }

    /// Marks `oid` as already in use so it is never allocated.
    ///
    /// This is used when fixed bootstrap OIDs are inserted into a catalog. If
    /// the OID lies below the next candidate (for example a bootstrap OID
    /// below `FirstNormalObjectId`) nothing happens and `false` is returned.
    /// Otherwise every OID up to and including `oid` is skipped and `true` is
    /// returned.
    pub fn reserve(&mut self, oid: Oid) -> bool {
        let value = oid.value();
        if value < self.next || self.remaining == 0 {
            return false;
        }
        let consumed = u64::from(value - self.next) + 1;
        if consumed > self.remaining {
            return false;
        }
        self.remaining -= consumed;
        self.next = if value == u32::MAX {
            self.start
        } else {
            value + 1
        };
        true
    }
}

impl Default for OidAllocator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{FIRST_NORMAL_OBJECT_ID, Oid, OidAllocator};

    #[test]
    fn oid_next_skips_zero() {
        assert_eq!(Oid::INVALID.next(), Oid::new(1));
        assert_eq!(Oid::new(u32::MAX).next(), Oid::new(1));
        assert_eq!(Oid::new(7).next(), Oid::new(8));
    }

    #[test]
    fn allocator_starts_at_first_normal_object_id() {
        let mut allocator = OidAllocator::new();
        assert_eq!(allocator.next_oid(), FIRST_NORMAL_OBJECT_ID);
        assert_eq!(allocator.allocate(), Ok(FIRST_NORMAL_OBJECT_ID));
        assert_eq!(allocator.allocate(), Ok(Oid::new(16_385)));
    }

    #[test]
    fn allocator_reports_exhaustion_after_wraparound() {
        let mut allocator = OidAllocator::with_start(Oid::new(u32::MAX - 1));
        assert_eq!(allocator.remaining(), 2);
        assert_eq!(allocator.allocate(), Ok(Oid::new(u32::MAX - 1)));
        assert_eq!(allocator.allocate(), Ok(Oid::new(u32::MAX)));
        assert!(allocator.is_exhausted());
        assert_eq!(allocator.allocate(), Err(crate::CatalogError::OutOfOids));
    }

    #[test]
    fn reserve_advances_past_fixed_oids() {
        let mut allocator = OidAllocator::with_start(Oid::new(100));
        assert!(allocator.reserve(Oid::new(103)));
        assert_eq!(allocator.next_oid(), Oid::new(104));
        assert_eq!(allocator.remaining(), u64::from(u32::MAX) - 104 + 1);
    }

    #[test]
    fn reserve_ignores_oids_below_the_candidate() {
        let mut allocator = OidAllocator::with_start(Oid::new(100));
        assert!(!allocator.reserve(Oid::new(50)));
        assert_eq!(allocator.next_oid(), Oid::new(100));
    }
}
