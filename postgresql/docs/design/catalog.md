# The system catalog

This chapter documents `rusty_catalog`: the system relations it implements,
the durable store layout, the `catalog.meta` header, system indexes and row
encodings, bootstrap, the catalog cache and invalidation, ACLs, catalog WAL
redo and recovery, and snapshot handles.

`rusty_catalog/src/lib.rs` wires the modules. The crate is
`#![forbid(unsafe_code)]` and `#![deny(missing_docs)]`.

## 1. System relations

`SYSTEM_RELATIONS` (`rusty_catalog/src/system.rs`) lists 27 heap-backed
relations whose names and OIDs are PostgreSQL's, but whose column sets are a
reduced subset of PostgreSQL's.

| relation | OID | natural key |
|---|---|---|
| `pg_tablespace` | 1213 | oid |
| `pg_shdepend` | 1214 | dbid,classid,objid,objsubid,refclassid,refobjid |
| `pg_type` | 1247 | oid |
| `pg_attribute` | 1249 | attrelid,attnum |
| `pg_proc` | 1255 | oid |
| `pg_class` | 1259 | oid |
| `pg_authid` | 1260 | oid |
| `pg_auth_members` | 1261 | oid |
| `pg_database` | 1262 | oid |
| `pg_shdescription` | 2396 | objoid,classoid |
| `pg_am` | 2601 | oid |
| `pg_attrdef` | 2604 | adrelid,adnum |
| `pg_constraint` | 2606 | oid |
| `pg_depend` | 2608 | classid,objid,objsubid,refclassid,refobjid,refobjsubid |
| `pg_description` | 2609 | objoid,classoid,objsubid |
| `pg_index` | 2610 | indexrelid |
| `pg_language` | 2612 | oid |
| `pg_namespace` | 2615 | oid |
| `pg_rewrite` | 2618 | oid |
| `pg_statistic` | 2619 | starelid,staattnum,stainherit |
| `pg_trigger` | 2620 | oid |
| `pg_extension` | 3079 | oid |
| `pg_policy` | 3256 | oid |
| `pg_collation` | 3456 | oid |
| `pg_enum` | 3501 | oid |
| `pg_subscription` | 6100 | oid |
| `pg_publication` | 6104 | oid |

Fifteen “auxiliary” catalogs are stored as untyped `AuxRow` values:
`pg_tablespace`, `pg_attrdef`, `pg_shdepend`, `pg_shdescription`, `pg_description`,
`pg_statistic`, `pg_language`, `pg_collation`, `pg_extension`, `pg_enum`,
`pg_trigger`, `pg_rewrite`, `pg_policy`, `pg_publication`, `pg_subscription`
(`AUX_CATALOGS`). Their natural keys come from `AUX_CATALOGS.key_columns`.

### 1.1 System indexes

`SYSTEM_INDEXES` declares 15 B-tree indexes with PostgreSQL OIDs:

```
pg_class_oid_index                       2662
pg_class_relname_nsp_index               2663
pg_attribute_relid_attnum_index          2679
pg_type_oid_index                        2703
pg_type_typname_nsp_index                 2704
pg_namespace_nspname_index               2684
pg_namespace_oid_index                   2685
pg_proc_oid_index                        2690
pg_database_datname_index                2671
pg_authid_rolname_index                  2677
pg_auth_members_role_member_index         2694
pg_index_indexrelid_index                2678
pg_constraint_oid_index                  2666
pg_depend_depender_index                 2673
pg_depend_reference_index                2674
```

All but the two `pg_depend` indexes are declared unique. The index files are
physically created non-unique (`BTreeIndex::create(&path, false)` in
`rusty_catalog/src/store.rs:CatalogStore::create_indexes`); uniqueness is
logical, enforced by catalog entries and MVCC visibility.

### 1.2 Row encodings

Scalar encodings (`rusty_catalog/src/system.rs` module docs):

- OIDs and `u32` fields are stored as `int4` bit patterns.
- Enum-like fields (`relkind`, `relpersistence`, `typcategory`, `prokind`,
  `provolatile`, `contype`, `deptype`) are one-character `text`.
- OID lists and attribute-number lists are space-separated decimals in `text`.
- String lists are joined with `U+001F`.
- ACLs use the `aclitem[]` text form with numeric role OIDs, or SQL NULL for
  the owner-only default.

`CatalogRow::encode`/`decode` map typed entries to `Vec<Datum>` and back.
Index keys use `encode_index_key`: tag 0 Null, 1 Bool, 2 Int2, 3 Int4, 4 Int8,
5 Text/Json/Jsonb with a `u32` length prefix; integers are little-endian and
other datums are rejected. A heap TID `(block, offset)` is packed into the
index's `u64` key as `(block << 16) | offset` (`rusty_catalog/src/redo.rs`).

## 2. Durable store

`rusty_catalog/src/store.rs` defines the layout:

```
<data dir>/
  base/1/<relation OID>          system heaps (rusty_heap::HeapTable)
  base/1/index/<index OID>       system indexes (rusty_index::BTreeIndex)
  pg_xact/                      commit log (rusty_mvcc::Clog)
  pg_wal/<relation OID>          per-heap WAL
  pg_wal/catalog                catalog WAL stream
  catalog.meta                  header (generation, next OID/XID, applied LSN)
  pg_control                    checkpoint/control data
```

Page and segment structure are not reimplemented here: heaps come from
`rusty_heap`, indexes from `rusty_index`, WAL from `rusty_wal` (16 MiB default
segments, timeline 1). This crate chooses file names, enables per-heap WAL
(`HeapTable::enable_wal`) and defines the catalog record formats.

### 2.1 `catalog.meta`

`CatalogMeta` (`rusty_catalog/src/meta.rs`) is a 40-byte CRC-checked header:

```
 0   8  magic "RYCATLG1"
 8   2  version 2
 10  2  unused
 12  8  generation
 20  4  next_oid
 24  4  next_xid
 28  8  applied_lsn
 36  4  CRC32C over bytes 0..36
```

`decode` rejects a short buffer, bad magic or version, a bad CRC and the
invalid next OID. Writes are temp file, fsync, rename, directory fsync
(`write_meta`).

## 3. Bootstrap

`Catalog::bootstrap` calls `bootstrap::populate`
(`rusty_catalog/src/bootstrap.rs`) in this order:

1. **Roles**: `postgres` (OID 10, superuser, login), the 15 predefined roles
   PostgreSQL ships (`pg_monitor` 3373 and so on), and `pg_database_owner`
   (OID 6171, `inherit = false`).
2. **Memberships**: `pg_monitor` is a member of `pg_read_all_settings`,
   `pg_read_all_stats` and `pg_stat_scan_tables` (`pg_auth_members` OIDs
   10308–10310).
3. **Databases**: `template1` (OID 1), `template0` (OID 4, no connections),
   `postgres` (OID 5); the two templates carry PostgreSQL's default
   `{=c/<superuser>,<superuser>=CTc/<superuser>}` ACL.
4. **Namespaces**: `pg_catalog` 11 and `information_schema` 13293 with
   `{<superuser>=UC/<superuser>,=U/<superuser>}`, `pg_toast` 99, and `public`
   2200 owned by `pg_database_owner` with
   `{pg_database_owner=UC/...,=U/...}`.
5. **Types**: 70 `CORE_TYPES` with PostgreSQL OIDs and categories, covering
   every built-in type `rusty_types` implements (numeric, string, date/time,
   network, geometric, bit-string, range, multirange, OID alias and JSON
   types), then one `_<name>` array type per valid `array_oid`.
6. **Core relations**: each `SYSTEM_RELATIONS` entry becomes a
   `RelKind::Table` in `pg_catalog` on the heap access method, `Permanent`,
   attnums `index + 1`, `not_null` from the schema.
7. **System indexes**: one `IndexEntry` each in `pg_catalog`, B-tree,
   attnums resolved by column name, `valid = true`.
8. **Shared rows**: `pg_tablespace` (`pg_default` 1663, `pg_global` 1664),
   `pg_language` (`internal`, `c`, `sql`, `plpgsql`), and `pg_shdescription`
   comments for the three initial databases.
9. **Dependencies**: every relation and type gets a `Normal` dependency on
   `pg_namespace:11`.

`CatalogStore::create` writes bootstrap rows in one committed transaction, so
generation moves from 0 to 1. Row order is: access methods, namespaces, roles,
memberships, databases, types, then per relation its attributes followed by its
`pg_class` row, then functions, indexes, constraints, dependencies and
auxiliary rows (`CatalogStore::bootstrap_rows`).

Because `SYSTEM_RELATIONS` drives both heap creation and the
`pg_class`/`pg_attribute` rows, the system relations catalogue themselves.
System indexes get `pg_index` rows but no `pg_class`/`pg_attribute` rows of
their own (`bootstrap.rs:add_system_indexes`).

## 4. Catalog cache and invalidation

`CatalogCache` (`rusty_catalog/src/cache.rs`) is a local
`HashMap<(Oid, CacheKey), CacheEntry>` with hit/miss counters and a generation.
`CacheKey` is `Oid`, `OidAttnum`, `Name`, `OidName` or `Bytes`; each
`CatalogKind` maps to its backing catalog OID.

Protocol:

- DDL accumulates `InvalidationMessage { catalog, key: Option<CacheKey> }`
  values in the `CatalogTransaction`; `key = None` drops every entry of that
  catalog.
- On commit, after the new catalog is published, the cache is updated with
  `cache.invalidate(meta.generation, &invalidations)`.
- `invalidate` always adopts the new generation, then retains only entries not
  matched by any message.

This is PostgreSQL-shaped invalidation but **local to one process/store**:
there is no shared-invalidation queue or cross-process signalling.
`invalidate_all` clears everything.

## 5. ACLs

`rusty_catalog/src/acl.rs` models PostgreSQL `aclitem`:

```
AclItem { grantee: Oid, privileges: Privileges, grantor: Oid }
text form: grantee=letters/grantor      (empty grantee = PUBLIC)
Acl = ordered Vec<AclItem>             text form: {item,item}
```

Privilege bits:

```
bit 0 Select r     bit 7  Execute X
bit 1 Insert a     bit 8  Usage U
bit 2 Update w     bit 9  Create C
bit 3 Delete d     bit 10 Connect c
bit 4 Truncate D   bit 11 Temporary T
bit 5 References x bit 12 Maintain m
bit 6 Trigger t
```

`Privileges::ALL` is `(1 << 13) - 1`. `grant` unions bits into an existing
grantee item and overwrites its grantor; `revoke` clears bits and drops an item
that becomes empty.

Checks:

- `Catalog::has_privilege` passes superusers and owners, then checks PUBLIC,
  the owner role reachable through membership, and every effective role's ACL
  item (`rusty_catalog/src/catalog.rs`).
- `Catalog::check_access` is stricter: it passes only superuser or owner and
  **ignores explicit ACL grants**.
- `effective_roles`/`collect_roles` expand membership recursively only when the
  role has `inherit` or is a superuser.
- `grant_role` rejects self-membership and cycles (DFS in `role_reaches`) and
  stores `grantor = Oid::INVALID`, `admin_option = false`.

ACLs are stored only for `pg_class`, `pg_attribute`, `pg_namespace`,
`pg_database` and `pg_proc`; other catalogs reject ACL rewrites with
`InvalidOperation` (`CatalogTransaction::rewrite_object`).

## 6. WAL redo and recovery

`rusty_catalog/src/redo.rs` defines `CATALOG_RMID = 42` and record kinds
`ROW_INSERT=1`, `ROW_UPDATE=2`, `ROW_DELETE=3`, `META=4`, `INDEX_INSERT=5`,
`INDEX_DELETE=6`. Payloads are little-endian integers and length-prefixed byte
strings.

`CatalogRedo::apply`:

- rejects foreign rmgrs;
- skips records at or below `applied_lsn`;
- decodes and dispatches;
- sets `applied_lsn` and bumps `replayed`.

Idempotency:

- `redo_row` scans visible rows by natural key and returns early if an
  identical value vector exists; an insert is skipped when any row with the key
  exists; an update first deletes existing rows with `CommandId::FIRST`;
- `redo_delete` deletes all rows with the key;
- `redo_meta` rejects a root-OID set that differs from this build's
  `SYSTEM_RELATIONS`, adopts generation only if newer, takes the max of
  next OID/XID and records the record's LSN;
- index redo checks membership before insert and ignores delete errors.

`CatalogStore::open` recovers:

1. validate `meta.applied_lsn <= last WAL record LSN`;
2. abort in-progress xids;
3. replay from `control.redo_lsn`;
4. rebuild inconsistent indexes;
5. write the recovered header and reload the catalog.

`abort_in_progress_xids` scans catalog records from the redo LSN, marks
`InProgress` xids `Aborted` in the CLOG, checkpoints it, and returns
`max_seen.next()`. `rebuild_inconsistent_indexes` runs when `BTreeIndex::check`
fails, when a heap row has no index entry, or when any row redo touched that
catalog.

## 7. Snapshots and MVCC integration

`CatalogStore` owns a `rusty_mvcc::TransactionManager` over the `pg_xact`
CLOG.

- Loading uses `Snapshot::new(INVALID, next_xid, vec![], CommandId::MAX)`, so
  the commit log alone decides visibility (`CatalogStore::load`).
- Index lookups fetch each heap TID through
  `fetch_visible(snapshot, clog, current_xid)`, so entries from aborted
  transactions are ignored (`lookup_by_index`).
- Deletes scan with the current snapshot and skip tuples that already have an
  `xmax` (`delete_matching`).

DDL visibility: a `CatalogTransaction` writes heap rows under its xid/cid
immediately, but they become visible to others only when
`manager.commit(handle)` marks the xid committed; the staged in-memory catalog
is published after that, and the cache is invalidated last. `Drop` aborts an
unfinished transaction.

`CatalogSnapshotHandle` owns an `Arc<Catalog>` clone plus the generation.
Because DDL needs `&mut CatalogStore`, a handle never observes a half-applied
change. The in-memory `Catalog` itself is a single image, not per-transaction
MVCC (`rusty_catalog/src/catalog.rs` module docs).

## 8. OIDs, names and relation descriptors

- `Oid` is a `u32` newtype where 0 is invalid and `next()` wraps
  `u32::MAX -> 1` (`rusty_catalog/src/oid.rs`).
- `FIRST_BOOTSTRAP_OBJECT_ID = 10_000`, `FIRST_NORMAL_OBJECT_ID = 16_384`.
  `OidAllocator` starts at 16384, tracks `start/next/remaining`, errors
  `OutOfOids` when exhausted, and `reserve(oid)` skips through `oid`.
  `CatalogStore::allocate_oid` persists `next_oid` in the header before
  publishing the OID in memory.
- `NAMEDATALEN = 64`, `MAX_IDENTIFIER_BYTES = 63`. Unquoted identifiers are
  ASCII-folded to lower case; quoted ones keep case and collapse `""`; stored
  names are validated and truncated multibyte-safely; empty names and NUL bytes
  are rejected (`rusty_catalog/src/name.rs`).
- `Relation { oid, name, namespace, relkind, owner, columns, options,
  persistence, acl }`; `RelKind` uses the codes `r i S t v m c f p I`,
  `Persistence` uses `p u t`, and `Attribute` carries `attnum`, `typmod`,
  `not_null`, `dropped`, `acl` and a `default_expr` from `pg_attrdef.adbin`
  (`rusty_catalog/src/relation.rs`).

## 9. Error taxonomy

`CatalogError` (`rusty_catalog/src/error.rs`): `NotFound`, `Duplicate`,
`InvalidName`, `PermissionDenied`, `OutOfOids`, `InvalidOperation`, `Corrupt`,
`Storage`.

Conversions map `HeapError`, `MvccError`, `StorageError`, `WalError` and
`IndexError` corrupt variants to `Corrupt` and other variants to `Storage`;
`IndexError::Duplicate` becomes `CatalogError::Duplicate`; `io::Error` becomes
`Storage`.

## 10. Concurrency rules

This crate defines no mutexes, latches, atomics or lock manager.
`CatalogStore` mutations require `&mut self`; reads take `&self`. The cache
requires `&mut` for lookup because it updates hit/miss counters. Snapshot
handles share an immutable `Arc<Catalog>`. Page-level concurrency and
durability belong to the heap, B-tree, WAL and MVCC layers below.

## 11. Security properties

- Names are validated and length-limited; NUL bytes are rejected.
- The catalog header, index keys and WAL records carry explicit lengths,
  magics and CRCs; malformed input is rejected rather than parsed optimistically.
- Authorization is enforced in `Catalog::has_privilege` / `check_access` and
  by `grant_privilege`/`revoke_privilege`, which require an ACL-bearing object.
- Superuser bypass is `Catalog::is_superuser`.
- Role membership cycles are rejected at grant time.
- Password storage: `pg_authid` carries `rolpassword` as nullable text; the
  catalog itself does not hash or verify it (the server does).
- Catalog WAL replay is idempotent by natural key and applied LSN, limiting
  duplicate effects after a crash.

## 12. Complexity notes

| operation | cost |
|---|---|
| lookup by OID index | B-tree O(log n) + one heap fetch |
| lookup by name | B-tree O(log n) |
| full catalog load | O(rows) over all system heaps |
| dependency scan | O(dependencies), linear `Vec` |
| cache lookup | O(1) hash |
| cache invalidate | O(cached entries) |
| role expansion | O(memberships), DFS |
| bootstrap | O(system relations + indexes + types) |
| redo | O(records), idempotent per row |

## 13. Known gaps

- **`check_access` ignores explicit ACL grants**; it admits only superuser or
  owner (`rusty_catalog/src/catalog.rs:Catalog::check_access`).
- **Grant option is neither represented nor enforced** (`aclitem` text has no
  grant-option marker; `rusty_catalog/src/acl.rs`).
- **ACL rewrites work only for five catalogs** (`pg_class`, `pg_attribute`,
  `pg_namespace`, `pg_database`, `pg_proc`); others reject them
  (`rusty_catalog/src/store.rs:CatalogTransaction::rewrite_object`).
- **No shared invalidation**: no sinval queue or cross-process broadcast
  (`rusty_catalog/src/cache.rs`).
- **Index files are non-unique**; uniqueness is logical only
  (`rusty_catalog/src/store.rs`).
- **`pg_class` decode drops `fillfactor` and `tablespace`**, forcing
  `None`/`Oid::INVALID` (`rusty_catalog/src/system.rs:CatalogRow::decode`).
- **Statistics are simplified**: MCVs truncated to 10, an 11-point histogram,
  empty `stanumbers2`, `stakind1` fixed to 1
  (`rusty_catalog/src/store.rs:statistics_rows`).
- **`REQUIRED_NONEMPTY` includes `pg_index`** although its doc comment says
  `pg_index` may legitimately be empty (`rusty_catalog/src/store.rs`).
- **`role.rs` says the password is not part of the entry and `rolpassword` is
  written NULL, but `RoleEntry` has a `password` field and `pg_authid` encodes
  it** (`rusty_catalog/src/role.rs`, `rusty_catalog/src/system.rs`).
- **Index relations get `pg_index` rows but no `pg_class`/`pg_attribute`
  rows at bootstrap** (`rusty_catalog/src/bootstrap.rs`).
- **Catalog views are not materialized**: `pg_roles`, `pg_settings`,
  `pg_tables`, `pg_indexes`, `pg_views`, `pg_matviews`, `pg_sequences` and the
  `information_schema` views have no rows because the engine has no built-in
  view support; the base relations and the `information_schema` namespace are
  present.
- **All 27 system relations are heaps**; the registered `columnar` access
  method is never used for catalogs (`rusty_catalog/src/bootstrap.rs`).
- **Dependencies are an unindexed `Vec`** scanned linearly
  (`rusty_catalog/src/catalog.rs`).
- **`contains_oid` assumes globally unique OID allocation**
  (`rusty_catalog/src/catalog.rs`).
- **`OidAllocator::reserve` skips a whole range up to a fixed OID and never
  reuses it** (`rusty_catalog/src/oid.rs`).
- **Redo ignores index-delete errors**, deletes updated rows with
  `CommandId::FIRST`, and any dirty catalog forces a full index rebuild
  (`rusty_catalog/src/redo.rs`).
- **Commit-log commit precedes the metadata WAL record**, so a crash can leave
  an unused OID gap (documented in `rusty_catalog/src/store.rs`).
